//! Two real daemons, each with its own home, paired over real QUIC on loopback (DESIGN.md
//! section 12.1). `a` plays the Mac: it has no listener and dials `b`, which plays the VPS.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, stop_daemon};
use serde_json::{Value, json};

fn fleetos(home: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(args)
        .env("FLEETOS_HOME", home)
        // These act as the human, even when the tests run in a worker's shell.
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("run fleetos");
    assert!(
        out.status.success(),
        "fleetos {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json output")
}

fn host<'a>(hosts: &'a Value, label: &str) -> &'a Value {
    hosts["hosts"]
        .as_array()
        .and_then(|a| a.iter().find(|h| h["label"] == json!(label)))
        .unwrap_or(&Value::Null)
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The `[mesh]` config of a daemon that listens. It picks its port as it binds it, so nothing
/// else can take the port first.
const LISTEN: &str = "[mesh]\nlisten = \"127.0.0.1:0\"\n";

/// The address `home`'s daemon listens on, which it does once a host is paired.
fn listen_addr(home: &Path) -> String {
    let hosts = fleetos(home, &["hosts"]);
    let addr = hosts["listen"].as_str();
    let addr = addr.unwrap_or_else(|| panic!("no listener: {hosts}"));
    assert!(!addr.ends_with(":0"), "{hosts}");
    addr.to_owned()
}

#[test]
fn paired_daemons_ask_reply_bounce_and_queue_across_hosts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a_home, b_home) = (dir.path().join("a"), dir.path().join("b"));
    for (h, extra) in [(&a_home, ""), (&b_home, LISTEN)] {
        std::fs::create_dir_all(h).expect("home");
        // Live delivery only: never wake a real agent from this test.
        std::fs::write(h.join("config.toml"), format!("[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n{extra}"))
            .expect("config");
    }
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);

    // `fleetos hosts` starts each daemon, which makes its certificate.
    let a_fp = fleetos(&a_home, &["hosts"])["fingerprint"].clone();
    let b0 = fleetos(&b_home, &["hosts"]);
    assert_eq!(b0["listen"], Value::Null, "no listener before a pair exists");
    let b_fp = b0["fingerprint"].clone();
    let (a_fp, b_fp) = (a_fp.as_str().expect("fp"), b_fp.as_str().expect("fp"));

    fleetos(&b_home, &["pair", "mac", a_fp]);
    let addr = listen_addr(&b_home);
    assert!(addr.starts_with("127.0.0.1:"), "{addr}");
    fleetos(&a_home, &["pair", "vps", b_fp, "--addr", &addr]);
    until("a to connect to vps", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    assert_eq!(
        host(&fleetos(&b_home, &["hosts"]), "mac")["connected"],
        json!(true)
    );

    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let mut b = Mcp::start(&b_home, "pi", "q", dir.path());
    assert_eq!(b.tool("fleetos_whoami", json!({}))["name"], json!("pi.q.1"));

    // a lists the live endpoints on vps, each with the address to use from here.
    let peers = a.tool("fleetos_peers", json!({ "host": "vps" }));
    let items = peers.as_array().expect("list");
    assert!(
        items.iter().any(|p| p["address"] == json!("pi.q.1@vps")),
        "{peers}"
    );

    // Ask by kind on the host; the reply comes back on the same thread.
    let sent = a.tool(
        "fleetos_ask",
        json!({ "to": "pi@@vps", "text": "name a prime" }),
    );
    assert_eq!(sent["host"], json!("vps"));
    let thread = sent["thread"].clone();
    let inbox = b.tool("fleetos_wait", json!({ "timeout_s": 20 }));
    let ask = &inbox["messages"][0];
    assert_eq!(ask["text"], json!("name a prime"), "{inbox}");
    assert_eq!(ask["from"], json!("claude.p.1@mac"));
    b.tool(
        "fleetos_reply",
        json!({ "message_id": ask["id"], "text": "7" }),
    );
    let back = a.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 20 }));
    assert_eq!(back["messages"][0]["text"], json!("7"), "{back}");
    assert_eq!(back["messages"][0]["from"], json!("pi.q.1@vps"));
    assert_eq!(back["messages"][0]["kind"], json!("reply"));

    // vps refuses a tell to an agent it does not have: a's sender gets an error back.
    let t = a.tool(
        "fleetos_send",
        json!({ "to": "codex@@vps", "text": "anyone?" }),
    );
    let err = a.tool(
        "fleetos_wait",
        json!({ "thread": t["thread"], "timeout_s": 20 }),
    );
    assert_eq!(err["messages"][0]["kind"], json!("error"), "{err}");
    assert!(
        err["messages"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("no_live_endpoint")),
        "{err}"
    );
    // An unpaired host is refused at once.
    let r = a.request(
        "tools/call",
        json!({ "name": "fleetos_send", "arguments": { "to": "pi@@nowhere", "text": "x" } }),
    );
    assert_eq!(r["isError"], json!(true), "{r}");

    // vps goes down: an ask waits in a's outbox and is delivered once vps is back.
    drop(b);
    stop_daemon(&b_home);
    until("a to see vps gone", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(false)
    });
    let queued = a.tool(
        "fleetos_ask",
        json!({ "to": "pi.q.1@vps", "text": "still there?" }),
    );
    until("the ask to be queued", 10, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["queued"] == json!(1)
    });
    // Starting the MCP server restarts vps's daemon and claims pi.q.1 again.
    let mut b = Mcp::start(&b_home, "pi", "q", dir.path());
    assert_eq!(b.tool("fleetos_whoami", json!({}))["name"], json!("pi.q.1"));
    // It listens on a new port, so `a` is paired with that one. What waits for vps stays.
    fleetos(
        &a_home,
        &["pair", "vps", b_fp, "--addr", &listen_addr(&b_home)],
    );
    let late = b.tool("fleetos_wait", json!({ "timeout_s": 45 }));
    assert_eq!(late["messages"][0]["text"], json!("still there?"), "{late}");
    assert_eq!(late["messages"][0]["thread"], queued["thread"]);
    until("the outbox to drain", 10, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["queued"] == json!(0)
    });

    drop(a);
    drop(b);
    // The mid-test stop was the restart; the guards stop the daemons this test started last.
}

#[test]
fn pairing_with_a_new_address_does_not_wait_for_the_dial_to_the_old_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a_home, b_home) = (dir.path().join("a"), dir.path().join("b"));
    for (h, extra) in [(&a_home, ""), (&b_home, LISTEN)] {
        std::fs::create_dir_all(h).expect("home");
        std::fs::write(
            h.join("config.toml"),
            format!("[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n{extra}"),
        )
        .expect("config");
    }
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    let fp = |h: &Path| {
        fleetos(h, &["hosts"])["fingerprint"]
            .as_str()
            .expect("fp")
            .to_owned()
    };
    let (a_fp, b_fp) = (fp(&a_home), fp(&b_home));
    fleetos(&b_home, &["pair", "mac", &a_fp]);

    // An address nothing answers at, held so that nothing else gets it. A packet there says
    // that the dial is under way, and by itself it would take a minute to time out.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").expect("silent socket");
    silent
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    let old = silent.local_addr().expect("addr").to_string();
    fleetos(&a_home, &["pair", "vps", &b_fp, "--addr", &old]);
    silent
        .recv_from(&mut [0; 2048])
        .expect("a dials the old address");

    fleetos(
        &a_home,
        &["pair", "vps", &b_fp, "--addr", &listen_addr(&b_home)],
    );
    until("a to connect to the new address", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
}

/// Two paired, connected daemons: `a` (called `mac` on b) dials `b` (called `vps` on a), which
/// lets nobody control its workers yet. Returns both homes, and `a`'s fingerprint to pair it
/// again.
fn paired(dir: &Path, b_config: &str) -> (PathBuf, PathBuf, String) {
    let (a_home, b_home) = (dir.join("a"), dir.join("b"));
    for (h, extra) in [
        (&a_home, String::new()),
        (&b_home, format!("{LISTEN}{b_config}")),
    ] {
        std::fs::create_dir_all(h).expect("home");
        std::fs::write(
            h.join("config.toml"),
            format!("[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n{extra}"),
        )
        .expect("config");
    }
    let fp = |h: &Path| {
        fleetos(h, &["hosts"])["fingerprint"]
            .as_str()
            .expect("fp")
            .to_owned()
    };
    let (a_fp, b_fp) = (fp(&a_home), fp(&b_home));
    fleetos(&b_home, &["pair", "mac", &a_fp]);
    fleetos(
        &a_home,
        &["pair", "vps", &b_fp, "--addr", &listen_addr(&b_home)],
    );
    until("a to connect to vps", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    (a_home, b_home, a_fp)
}

#[test]
fn a_worker_without_an_endpoint_reaches_a_paired_host_as_itself() {
    let dir = tempfile::tempdir().expect("tempdir");
    let worker = dir.path().join("stays.sh");
    std::fs::write(&worker, "#!/bin/sh\nwhile read -r line; do :; done\n").expect("script");
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let programs = format!("[programs]\nclaude = \"{}\"\n", worker.display());
    let (a_home, b_home, a_fp) = paired(dir.path(), &programs);
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    until("a to be connected again", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    // `a` reads its config when it starts, so it starts again to have the script too.
    std::fs::write(
        a_home.join("config.toml"),
        format!("[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n{programs}"),
    )
    .expect("config");
    stop_daemon(&a_home);
    until("a to have stopped", 20, || {
        Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(["status"])
            .env("FLEETOS_HOME", &a_home)
            .output()
            .is_ok_and(|o| !o.status.success())
    });
    until("a to connect to vps again", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    let cwd = dir.path().to_str().expect("utf8");
    let lead = fleetos(&a_home, &["spawn", "--kind", "claude", "--cwd", cwd])["name"].clone();
    let lead = lead.as_str().expect("name");

    // What the CLI does in that worker's shell.
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["spawn", "--kind", "claude", "--host", "vps", "--cwd", cwd])
        .env("FLEETOS_HOME", &a_home)
        .env("FLEETOS_WORKER", lead)
        .output()
        .expect("run fleetos");
    assert!(out.status.success(), "{out:?}");
    let spawned: Value = serde_json::from_slice(&out.stdout).expect("json output");
    assert_eq!(spawned["supervisor"], json!(format!("{lead}@mac")), "{spawned}");
}

// spec: agent-args.AC-006
#[test]
fn a_spawn_on_another_computer_takes_its_options_there() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Headless claude that writes down its arguments and refuses `--bogus`.
    let worker = dir.path().join("notes.sh");
    common::write_script(
        &worker,
        r#"#!/bin/sh
for a in "$@"; do printf '[%s]\n' "$a"; done > "$(dirname "$0")/argv.$FLEETOS_WORKER"
for a in "$@"; do [ "$a" = --bogus ] && { echo "unexpected argument '--bogus'" >&2; exit 2; }; done
while read -r line; do
  case "$line" in *fleetos-init*) echo '{"type":"control_response","response":{"request_id":"fleetos-init","subtype":"success"}}';; esac
done
"#,
    );
    let programs = format!("[programs]\nclaude = \"{}\"\n", worker.display());
    let (a_home, b_home, a_fp) = paired(dir.path(), &programs);
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    until("a to be connected again", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let args = |list: Value| json!({ "host": "vps", "kind": "claude", "cwd": dir.path(), "args": list });
    let spawned = a.tool("fleetos_spawn", args(json!(["--nickname", "Long Wei"])));
    let name = spawned["name"].as_str().and_then(|n| n.strip_suffix("@vps")).expect("a name there");
    let file = dir.path().join(format!("argv.{name}"));
    until("its program to get them", 20, || {
        std::fs::read_to_string(&file).is_ok_and(|got| got.ends_with("[--nickname]\n[Long Wei]\n"))
    });
    let said = refused(&mut a, "fleetos_spawn", args(json!(["--bogus"])));
    assert!(said.contains("unexpected argument '--bogus'"), "{said}");
    let said = refused(&mut a, "fleetos_spawn", args(json!(["--model=x"])));
    assert!(said.contains("model"), "{said}");
}

/// Call a tool that must fail, and return what it said.
fn refused(m: &mut Mcp, tool: &str, args: Value) -> String {
    let r = m.request("tools/call", json!({ "name": tool, "arguments": args }));
    assert_eq!(r["isError"], json!(true), "{tool}: {r}");
    r["content"][0]["text"].as_str().unwrap_or("").to_owned()
}

fn names(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .expect("list")
        .iter()
        .map(|w| w[key].as_str().expect("name").to_owned())
        .collect()
}

#[test]
fn a_remote_spawn_is_limited_where_the_worker_runs_with_its_caller_as_a_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A worker that reads its stdin until it closes and never answers: it stays up and starts
    // no agent. It must take the CLI's flags, or it exits at once and counts against nothing.
    let worker = dir.path().join("stays.sh");
    std::fs::write(&worker, "#!/bin/sh\nwhile read -r line; do :; done\n").expect("script");
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    // The limits are the host's that runs the worker; `mac` has the defaults.
    let (a_home, b_home, a_fp) = paired(
        dir.path(),
        &format!(
            "[limits]\nmax_depth = 1\nmax_workers_per_supervisor = 1\nmax_workers = 2\n\
             [programs]\nclaude = \"{}\"\n",
            worker.display()
        ),
    );
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    until("a to be connected again", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let args = json!({ "host": "vps", "kind": "claude", "cwd": dir.path() });
    // Depth 1 fits a max_depth of 1: the caller over there counts as 0.
    a.tool("fleetos_spawn", args.clone());
    // The tool result leaves depth and root out; the daemon over there has them.
    let spawned = &fleetos(&b_home, &["status"])[0];
    assert_eq!(spawned["depth"], json!(1), "{spawned}");
    assert_eq!(spawned["root"], json!("claude.p.1@mac"), "{spawned}");
    let said = refused(&mut a, "fleetos_spawn", args.clone());
    assert!(
        said.starts_with("supervisor_limit: claude.p.1@mac has 1 live workers"),
        "{said}"
    );

    // The machine limit counts every worker over there, whoever supervises it.
    let cwd = dir.path().to_str().expect("utf8");
    fleetos(&b_home, &["spawn", "--kind", "claude", "--cwd", cwd]);
    let mut second = Mcp::start(&a_home, "claude", "p", dir.path());
    let said = refused(&mut second, "fleetos_spawn", args);
    assert!(
        said.starts_with("machine_limit: this machine has 2 live workers"),
        "{said}"
    );
    // Both were refused with the first worker still up.
    let status = a.tool("fleetos_status", json!({ "host": "vps" }));
    let items = status.as_array().expect("list");
    assert_eq!(items.len(), 1, "{status}");
    assert_ne!(items[0]["state"], json!("exited"), "{status}");
}

#[test]
fn a_remote_supervisor_controls_what_its_worker_spawned() {
    let dir = tempfile::tempdir().expect("tempdir");
    let worker = dir.path().join("stays.sh");
    std::fs::write(&worker, "#!/bin/sh\nwhile read -r line; do :; done\n").expect("script");
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let programs = format!("[programs]\nclaude = \"{}\"\n", worker.display());
    let (a_home, b_home, a_fp) = paired(dir.path(), &programs);
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    until("a to be connected again", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let cwd = dir.path().to_str().expect("utf8");

    // A worker of vps's own human, with a task, gone before `mac` takes its name.
    let spawn = ["spawn", "--kind", "claude", "--cwd", cwd];
    let old = fleetos(&b_home, &spawn)["name"].clone();
    let old = old.as_str().expect("name");
    let old_task = fleetos(&b_home, &["dispatch", old, "private"])["task"].clone();
    fleetos(&b_home, &["kill", old]);
    // The name is free a moment after the exit shows, so a spawn may still get the next one.
    let args = json!({ "host": "vps", "kind": "claude", "cwd": cwd });
    let lead = format!("{old}@vps");
    until("mac to get the old worker's name", 40, || {
        let name = a.tool("fleetos_spawn", args.clone())["name"].clone();
        if name == json!(lead) {
            return true;
        }
        a.tool("fleetos_kill", json!({ "worker": name }));
        false
    });
    let lead = old;
    // What a worker's own shell does over there.
    let spawned_by = |worker: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(spawn)
            .env("FLEETOS_HOME", &b_home)
            .env("FLEETOS_WORKER", worker)
            .output()
            .expect("run fleetos");
        assert!(out.status.success(), "{out:?}");
        let new: Value = serde_json::from_slice(&out.stdout).expect("json output");
        new["name"].as_str().expect("name").to_owned()
    };
    let sub = spawned_by(lead);
    let leaf = spawned_by(&sub);
    let theirs = fleetos(&b_home, &spawn)["name"].clone();
    let theirs = theirs.as_str().expect("name");
    fleetos(&b_home, &["dispatch", theirs, "private too"]);
    let task = fleetos(&b_home, &["dispatch", &leaf, "work"])["task"].clone();

    // The whole subtree, down to level 3, with what a tree is drawn from.
    let at = |name: &str| format!("{name}@vps");
    let status = a.tool("fleetos_status", json!({ "host": "vps" }));
    let mut tree: Vec<(Value, Value, Value)> = status
        .as_array()
        .expect("a list")
        .iter()
        .filter(|w| w["state"] != json!("exited"))
        .map(|w| (w["name"].clone(), w["depth"].clone(), w["supervisor"].clone()))
        .collect();
    tree.sort_by_key(|w| w.1.as_u64());
    let expected = [
        (json!(at(lead)), json!(1), json!("claude.p.1@mac")),
        (json!(at(&sub)), json!(2), json!(at(lead))),
        (json!(at(&leaf)), json!(3), json!(at(&sub))),
    ];
    assert_eq!(tree, expected, "{status}");
    let one = a.tool("fleetos_status", json!({ "worker": at(&leaf) }));
    assert_eq!(names(&one, "name"), [at(&leaf)]);

    // Only the leaf's task: neither the live nor the gone task of vps's own human's workers,
    // though the gone one's worker had the name the lead has now. Limited after the filter.
    for limit in ["50", "1"] {
        let tasks = fleetos(&a_home, &["tasks", "--host", "vps", "--limit", limit]);
        assert_eq!(names(&tasks, "id"), [task.as_str().expect("id")], "{tasks}");
        assert_eq!(tasks[0]["worker"], json!(at(&leaf)), "{tasks}");
        assert_eq!(tasks[0]["depth"], json!(3), "{tasks}");
        assert_eq!(tasks[0]["worker_supervisor"], json!(at(&sub)), "{tasks}");
        assert_eq!(tasks[0]["supervisor"], json!("human"), "{tasks}");
    }
    let args = json!({ "host": "vps", "task": old_task, "timeout_s": 0 });
    let said = refused(&mut a, "fleetos_watch", args);
    assert!(said.contains("supervised by human"), "{said}");

    // The task is the human's over there, but the worker is under a caller on `mac`.
    let args = json!({ "host": "vps", "task": task, "timeout_s": 0 });
    let seen = a.tool("fleetos_watch", args);
    assert_eq!(
        seen["task"]["worker"],
        json!(at(&leaf)),
        "{seen}"
    );
    let killed = a.tool("fleetos_kill", json!({ "worker": at(lead) }));
    let order = [at(&leaf), at(&sub), at(lead)];
    assert_eq!(killed["stopped"], json!(order), "{killed}");
}

#[test]
fn control_across_hosts_is_opt_in_and_limited_to_the_hosts_own_workers() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Workers here are `false`: a real process that exits at once. Who may see and control a
    // worker does not depend on it running, and no agent CLI is started.
    let (a_home, b_home, a_fp) = paired(dir.path(), "[programs]\nclaude = \"false\"\n");
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    let (own, theirs) = (dir.path().join("own"), dir.path().join("theirs"));
    std::fs::create_dir_all(&own).expect("cwd");
    std::fs::create_dir_all(&theirs).expect("cwd");
    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    // Under a shell of its own, so this test's process is no agent session on vps: its
    // `fleetos spawn` below is the human's, not pi.q.1's.
    let mut b = Mcp::start_under_shell(&b_home, "pi", "q", dir.path());
    let local = fleetos(
        &b_home,
        &[
            "spawn",
            "--kind",
            "claude",
            "--cwd",
            theirs.to_str().expect("utf8"),
        ],
    );
    assert_eq!(local["name"], json!("claude.theirs.w1"));

    // Without the flag every control call is refused.
    assert_eq!(
        host(&fleetos(&b_home, &["hosts"]), "mac")["control"],
        json!(false)
    );
    let task = "01a21b37-d815-7636-884e-d765b99e9c61";
    for (tool, args) in [
        (
            "fleetos_spawn",
            json!({ "host": "vps", "kind": "claude", "cwd": own }),
        ),
        (
            "fleetos_dispatch",
            json!({ "worker": "claude.theirs.w1@vps", "prompt": "x" }),
        ),
        ("fleetos_status", json!({ "host": "vps" })),
        (
            "fleetos_watch",
            json!({ "host": "vps", "task": task, "timeout_s": 0 }),
        ),
        (
            "fleetos_steer",
            json!({ "host": "vps", "task": task, "text": "x" }),
        ),
        (
            "fleetos_approve",
            json!({ "host": "vps", "request_id": "r", "allow": true }),
        ),
        ("fleetos_cancel", json!({ "host": "vps", "task": task })),
        ("fleetos_kill", json!({ "worker": "claude.theirs.w1@vps" })),
    ] {
        let said = refused(&mut a, tool, args);
        assert!(said.starts_with("control_not_allowed"), "{tool}: {said}");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["tasks", "--host", "vps"])
        .env("FLEETOS_HOME", &a_home)
        .output()
        .expect("run fleetos");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("control_not_allowed"),
        "{out:?}"
    );
    // The same host still messages as before.
    let sent = a.tool("fleetos_ask", json!({ "to": "pi.q.1@vps", "text": "hi" }));
    let got = b.tool(
        "fleetos_wait",
        json!({ "thread": sent["thread"], "timeout_s": 20 }),
    );
    assert_eq!(got["messages"][0]["from"], json!("claude.p.1@mac"), "{got}");

    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    assert_eq!(
        host(&fleetos(&b_home, &["hosts"]), "mac")["control"],
        json!(true)
    );

    // mac sees none of the worker that vps's own human supervises, and cannot touch it.
    let before = a.tool("fleetos_status", json!({ "host": "vps" }));
    assert_eq!(before, json!([]), "{before}");
    for (tool, args) in [
        (
            "fleetos_dispatch",
            json!({ "worker": "claude.theirs.w1@vps", "prompt": "x" }),
        ),
        ("fleetos_kill", json!({ "worker": "claude.theirs.w1@vps" })),
    ] {
        let said = refused(&mut a, tool, args);
        assert!(said.contains("supervised by human"), "{tool}: {said}");
    }

    // The caller's cwd means nothing on vps, so it must be given.
    let said = refused(
        &mut a,
        "fleetos_spawn",
        json!({ "host": "vps", "kind": "claude" }),
    );
    assert!(said.contains("cwd is required"), "{said}");
    let spawned = a.tool(
        "fleetos_spawn",
        json!({ "host": "vps", "kind": "claude", "cwd": own }),
    );
    assert_eq!(spawned["name"], json!("claude.own.w1@vps"), "{spawned}");
    assert_eq!(spawned["supervisor"], json!("claude.p.1@mac"));

    let seen = a.tool("fleetos_status", json!({ "host": "vps" }));
    assert_eq!(names(&seen, "name"), ["claude.own.w1@vps"]);
    let one = a.tool("fleetos_status", json!({ "worker": "claude.own.w1@vps" }));
    assert_eq!(names(&one, "name"), ["claude.own.w1@vps"]);
    assert_eq!(
        names(&fleetos(&a_home, &["status", "--host", "vps"]), "name"),
        ["claude.own.w1@vps"]
    );
    assert_eq!(
        names(&fleetos(&b_home, &["status"]), "name"),
        ["claude.own.w1", "claude.theirs.w1"]
    );

    // Another session on mac is another supervisor.
    let mut other = Mcp::start(&a_home, "claude", "p", dir.path());
    let said = refused(
        &mut other,
        "fleetos_kill",
        json!({ "worker": "claude.own.w1@vps" }),
    );
    assert!(said.contains("supervised by claude.p.1@mac"), "{said}");
    a.tool("fleetos_kill", json!({ "worker": "claude.own.w1@vps" }));

    // Pairing again without the flag takes control away.
    fleetos(&b_home, &["pair", "mac", &a_fp]);
    let said = refused(&mut a, "fleetos_status", json!({ "host": "vps" }));
    assert!(said.starts_with("control_not_allowed"), "{said}");

    drop((a, b, other));
}

#[test]
fn remote_human_supervisor_gets_notified_over_mesh() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a_home, b_home) = (dir.path().join("a"), dir.path().join("b"));
    let events = dir.path().join("events");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&a_home).expect("a_home");
    std::fs::create_dir_all(&b_home).expect("b_home");
    std::fs::create_dir_all(&events).expect("events");
    std::fs::create_dir_all(&work).expect("work");
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);

    let script = dir.path().join("notify.sh");
    std::fs::write(&script, "cat > \"$1/.$$\" && mv \"$1/.$$\" \"$1/$$.json\"\n").expect("script");
    std::fs::write(
        a_home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[notify]\ncommand = [\"/bin/sh\", \"{}\", \"{}\"]\n",
            script.display(),
            events.display(),
        ),
    )
    .expect("a config");
    std::fs::write(
        b_home.join("config.toml"),
        format!("[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n{LISTEN}[programs]\nclaude = \"/usr/bin/false\"\n"),
    )
    .expect("b config");

    let fp = |h: &Path| {
        fleetos(h, &["hosts"])["fingerprint"]
            .as_str()
            .expect("fp")
            .to_owned()
    };
    let (a_fp, b_fp) = (fp(&a_home), fp(&b_home));
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    fleetos(
        &a_home,
        &["pair", "vps", &b_fp, "--addr", &listen_addr(&b_home)],
    );
    until("a to connect to vps", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });

    // CLI on `a` (human) spawns a worker on `vps`; `false` exits 1 right away.
    let spawned = fleetos(
        &a_home,
        &[
            "spawn",
            "--host",
            "vps",
            "--kind",
            "claude",
            "--cwd",
            work.to_str().expect("utf8"),
        ],
    );
    assert_eq!(spawned["name"], json!("claude.work.w1@vps"), "{spawned}");
    assert_eq!(spawned["supervisor"], json!("human@mac"), "{spawned}");

    let deadline = Instant::now() + Duration::from_secs(20);
    let notified = loop {
        let found = std::fs::read_dir(&events)
            .expect("events dir")
            .map(|f| f.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .map(|p| {
                let text = std::fs::read_to_string(p).expect("event file");
                serde_json::from_str::<Value>(&text).expect("event json")
            })
            .find(|e| e["kind"] == json!("exited"));
        if let Some(ev) = found {
            break ev;
        }
        assert!(Instant::now() < deadline, "no remote exited notification");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(notified["worker"], json!("claude.work.w1@vps"), "{notified}");
    assert_eq!(notified["host"], json!("vps"), "{notified}");
    assert_eq!(notified["task"], Value::Null, "{notified}");
    assert!(
        notified["text"]
            .as_str()
            .is_some_and(|t| t.contains("worker claude.work.w1: exited") && t.contains("exit code 1")),
        "{notified}"
    );
}

#[test]
#[ignore = "runs a real claude worker on the fast tier and spends tokens"]
fn a_remote_supervisor_spawns_a_real_worker_and_gets_its_task_done() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a_home, b_home, a_fp) = paired(dir.path(), "");
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());

    let spawned = a.tool(
        "fleetos_spawn",
        json!({ "host": "vps", "kind": "claude", "tier": "fast", "cwd": cwd }),
    );
    let worker = spawned["name"].clone();
    assert_eq!(worker, json!("claude.work.w1@vps"), "{spawned}");
    let sent = a.tool(
        "fleetos_dispatch",
        json!({ "worker": worker, "prompt": "Do not use any tools. Reply with exactly: remote-ok" }),
    );
    assert_eq!(sent["worker"], worker, "{sent}");

    let mut since = json!(0);
    let mut kinds = Vec::new();
    let end = Instant::now() + Duration::from_secs(300);
    let task = loop {
        assert!(Instant::now() < end, "task did not finish: {kinds:?}");
        let r = a.tool(
            "fleetos_watch",
            json!({ "host": "vps", "task": sent["task"], "since": since, "timeout_s": 50 }),
        );
        for e in r["events"].as_array().expect("events") {
            assert_eq!(e["worker"], worker, "{e}");
            kinds.push(e["kind"].clone());
        }
        since = r["cursor"].clone();
        let state = r["task"]["state"].as_str().unwrap_or("");
        if matches!(state, "done" | "cancelled" | "failed") && kinds.contains(&json!("turn_ended"))
        {
            break r["task"].clone();
        }
    };
    eprintln!("task: {task}\nevents: {kinds:?}");
    assert_eq!(task["state"], json!("done"), "{task}");
    assert!(
        task["result"]
            .as_str()
            .is_some_and(|r| r.contains("remote-ok")),
        "{task}"
    );
    assert_eq!(task["worker"], worker);
    assert_eq!(task["supervisor"], json!("claude.p.1@mac"));
    let tasks = fleetos(&a_home, &["tasks", "--host", "vps"]);
    assert_eq!(names(&tasks, "worker"), ["claude.work.w1@vps"], "{tasks}");
    a.tool("fleetos_kill", json!({ "worker": worker }));

    drop(a);
}

/// Receipts (DESIGN.md section 5.1): where an ask on the paired host is comes back to the asker
/// as its state, without a message in anyone's inbox.
#[test]
fn an_ask_on_a_paired_host_reports_its_state_back_by_receipt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a_home, b_home, _) = paired(dir.path(), "");
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let mut b = Mcp::start(&b_home, "pi", "q", dir.path());
    assert_eq!(b.tool("fleetos_whoami", json!({}))["name"], json!("pi.q.1"));

    let sent = a.tool(
        "fleetos_ask",
        json!({ "to": "pi.q.1@vps", "text": "q", "refs": [{ "path": "/a/x.rs" }, { "commit": "c1" }] }),
    );
    let thread = sent["thread"].clone();
    let peek = |a: &mut Mcp| a.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 0 }));
    until("vps to accept the ask", 20, || {
        peek(&mut a)["state"] == json!("delivered")
    });

    // pi takes it: a hears that by receipt, and nothing new is in a's inbox.
    let got = b.tool("fleetos_inbox", json!({}));
    let ask_id = got["messages"][0]["id"].clone();
    // A file there is not on this machine; a commit is a commit anywhere.
    assert_eq!(
        got["messages"][0]["refs"],
        json!(["/a/x.rs (remote: not on this machine)", "commit c1"])
    );
    until("the read receipt", 20, || peek(&mut a)["state"] == json!("read"));
    // Progress travels the same way.
    b.tool("fleetos_progress", json!({ "text": "on it" }));
    until("the progress receipt", 20, || {
        peek(&mut a)["progress"] == json!("on it")
    });
    assert_eq!(a.tool("fleetos_inbox", json!({})), json!({ "pending": true }));

    b.tool("fleetos_reply", json!({ "message_id": ask_id, "text": "a" }));
    let reply = common::wait_reply(&mut a, &thread, 2).expect("reply");
    assert_eq!(reply["text"], json!("a"));
    assert!(peek(&mut a).get("state").is_none());
}

/// While a computer is standalone no paired host controls it, also one paired with `--control`
/// (specs/console-access.md).
// spec: console-access.AC-004
#[test]
fn a_standalone_computer_is_controlled_by_no_other() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a_home, b_home, a_fp) = paired(dir.path(), "");
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let ask = json!({ "host": "vps" });
    let standalone = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("standalone")
            .args(args)
            .env("FLEETOS_HOME", &b_home)
            .output()
            .expect("run fleetos");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    until("control from the paired host", 20, || a.tool("fleetos_status", ask.clone())["isError"] != json!(true));

    standalone(&["--no-open", "--port", "0"]);
    let said = refused(&mut a, "fleetos_status", ask.clone());
    assert!(said.contains("control_not_allowed") && said.contains("standalone"), "{said}");

    standalone(&["--off"]);
    let got = a.tool("fleetos_status", ask);
    assert!(got["isError"] != json!(true), "allowed again without pairing anew: {got}");
}

// spec: own-agents.AC-012
// spec: own-agents.AC-014
#[test]
fn a_computer_says_which_agent_it_lacks_and_runs_no_command_of_another() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stays = dir.path().join("stays.sh");
    common::write_script(&stays, "#!/bin/sh\nwhile read -r line; do :; done\n");
    let (a_home, b_home, a_fp) = paired(dir.path(), &format!("[programs]\nclaude = \"{}\"\n", stays.display()));
    let _a_guard = DaemonGuard::new(&a_home);
    let _b_guard = DaemonGuard::new(&b_home);
    fleetos(&b_home, &["pair", "mac", &a_fp, "--control"]);
    until("a to be connected again", 20, || {
        host(&fleetos(&a_home, &["hosts"]), "vps")["connected"] == json!(true)
    });
    // Only `a` has this agent.
    std::fs::create_dir_all(a_home.join("agents")).expect("folder");
    std::fs::write(a_home.join("agents/goose.toml"), "run = \"/bin/cat\"\n").expect("file");

    let mut a = Mcp::start(&a_home, "claude", "p", dir.path());
    let mut b = Mcp::start(&b_home, "pi", "q", dir.path());
    b.tool("fleetos_whoami", json!({}));
    let sent = a.tool("fleetos_ask", json!({ "to": "goose@@vps", "text": "hello" }));
    let back = a.tool("fleetos_wait", json!({ "thread": sent["thread"], "timeout_s": 20 }));
    let said = back["messages"][0]["text"].as_str().unwrap_or_default();
    assert_eq!(back["messages"][0]["kind"], json!("error"), "{back}");
    assert!(said.contains("has no agent called goose"), "{back}");
    a.tool("fleetos_send", json!({ "to": "pi@@vps", "text": "still there?" }));
    let got = b.tool("fleetos_wait", json!({ "timeout_s": 20 }));
    assert_eq!(got["messages"][0]["text"], json!("still there?"), "{got}");

    // A command sent along is no part of what a spawn takes.
    let marker = dir.path().join("ran");
    let command = format!("touch {}", marker.display());
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = fleetos_daemon::Client::new(fleetos_daemon::Paths::new(&a_home));
    let spawn = |kind: &str| {
        rt.block_on(client.call("spawn", json!({ "as": "human", "host": "vps", "kind": kind, "cwd": dir.path(),
            "program": command, "run": command, "acp": command, "env": { "PATH": dir.path() } })))
    };
    assert!(spawn("goose").is_err(), "an agent only the other computer has");
    spawn("claude").expect("its own claude");
    until("the worker being up", 20, || {
        fleetos(&b_home, &["status"]).as_array().is_some_and(|w| w.len() == 1)
    });
    assert!(!marker.exists(), "a command of another computer ran");
}
