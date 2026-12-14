//! A worker starts only the MCP servers of the user's that `[workers] mcp` names (DESIGN.md
//! section 9.9). A real daemon and a shell script in claude's place, no mocks.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::DaemonGuard;

/// Notes the arguments it got, and what the config file among them held, then stays up.
const CLAUDE: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s\n' "$@" > "$here/args.new"
for arg in "$@"; do
  case "$arg" in
    */worker-mcp/*) cp -p "$arg" "$here/servers.json" ;;
  esac
done
mv "$here/args.new" "$here/args"
while read -r line; do :; done
"#;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.wait();
    }
}

/// A claude worker spawned with no `mcp` has every tool of the user's own session: no
/// `--strict-mcp-config`, so plugins (SpecOS, CodeOS, PlanOS) and config servers load.
// spec: worker-tools.AC-001
// spec: worker-tools.AC-002
// spec: worker-tools.AC-004
#[test]
fn a_claude_worker_has_the_users_whole_toolset_by_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    let script = dir.path().join("claude.sh");
    std::fs::write(&script, CLAUDE).expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let user = dir.path().join("user");
    std::fs::create_dir_all(&user).expect("user home");
    let config = format!(
        "[wake]\nenabled = false\n[workers]\nmcp = [\"memoryos\"]\n[programs]\nclaude = \"{}\"\n",
        script.display()
    );
    std::fs::write(home.join("config.toml"), config).expect("config");
    let daemon = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .arg("daemon")
        .env("FLEETOS_HOME", &home)
        .env("HOME", &user)
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start daemon");
    let _daemon = Reaped(daemon);
    let _stop = DaemonGuard::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = Client::new(Paths::new(&home));
    wait_for("the daemon answering", || {
        rt.block_on(client.call("ping", json!(null))).is_ok()
    });

    let refused = rt
        .block_on(client.call("spawn", json!({ "as": "human", "kind": "claude", "cwd": dir.path(), "mcp": "some" })))
        .expect_err("mcp some is refused")
        .to_string();
    assert!(refused.contains("all") && refused.contains("config"), "{refused}");

    rt.block_on(client.call("spawn", json!({ "as": "human", "kind": "claude", "cwd": dir.path() })))
        .expect("spawn");
    wait_for("the worker starting", || dir.path().join("args").exists());
    let args = std::fs::read_to_string(dir.path().join("args")).expect("args");
    assert!(!args.lines().any(|a| a == "--strict-mcp-config"), "{args}");
    assert!(args.contains(r#""fleetos""#), "fleetos is still attached: {args}");
}

#[test]
fn a_claude_worker_starts_only_the_named_servers_of_the_users() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    let script = dir.path().join("claude.sh");
    std::fs::write(&script, CLAUDE).expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let user = dir.path().join("user");
    std::fs::create_dir_all(&user).expect("user home");
    let theirs = json!({ "mcpServers": {
        "memoryos": { "command": "memory", "env": { "TOKEN": "not-for-ps" } },
        "discord": { "command": "discord" },
    }});
    std::fs::write(user.join(".claude.json"), theirs.to_string()).expect("claude config");
    let config = format!(
        "[wake]\nenabled = false\n[workers]\nmcp = [\"memoryos\", \"nope\"]\n\
         [programs]\nclaude = \"{}\"\n",
        script.display()
    );
    std::fs::write(home.join("config.toml"), config).expect("config");

    // The daemon looks for the user's configs under its own home directory.
    let daemon = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .arg("daemon")
        .env("FLEETOS_HOME", &home)
        .env("HOME", &user)
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start daemon");
    let _daemon = Reaped(daemon);
    // Declared after, so the daemon is stopped before the wait for it.
    let _stop = DaemonGuard::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = Client::new(Paths::new(&home));
    wait_for("the daemon answering", || {
        rt.block_on(client.call("ping", json!(null))).is_ok()
    });
    let call = |method: &str, params: Value| {
        rt.block_on(client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    };
    // A lean worker, asked for on purpose.
    // spec: worker-tools.AC-003
    let params = json!({ "as": "human", "kind": "claude", "cwd": dir.path(), "mcp": "config" });
    let worker = call("spawn", params)["name"]
        .as_str()
        .expect("name")
        .to_owned();
    wait_for("the worker starting", || dir.path().join("args").exists());

    let args = std::fs::read_to_string(dir.path().join("args")).expect("args");
    assert!(args.lines().any(|a| a == "--strict-mcp-config"), "{args}");
    assert!(
        args.contains(r#""fleetos""#),
        "fleetos is still attached: {args}"
    );
    assert!(!args.contains("not-for-ps"), "{args}");
    assert!(!args.contains("discord"), "{args}");
    let kept = dir.path().join("servers.json");
    let mode = std::fs::metadata(&kept)
        .expect("servers")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let kept: Value =
        serde_json::from_str(&std::fs::read_to_string(&kept).expect("servers")).expect("json");
    assert_eq!(
        kept,
        json!({ "mcpServers": { "memoryos": theirs["mcpServers"]["memoryos"] } })
    );
    let said = call("events", json!({ "since": 0, "kinds": ["note"] }));
    assert!(said.to_string().contains("nope (not in .claude.json user or project scope, nor .mcp.json)"), "{said}");

    let file = Paths::new(&home).worker_mcp(&worker);
    assert!(file.exists());
    call("kill", json!({ "as": "human", "worker": worker }));
    wait_for("the file going with the worker", || !file.exists());
}
