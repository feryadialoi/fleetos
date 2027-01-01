//! Shared by the integration tests: drive a real `fleetos mcp` process over stdio.
#![allow(dead_code)]

pub mod push_stub;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

pub struct Mcp {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    next: u64,
    /// The server's answer to `initialize`.
    pub init: Value,
}

impl Mcp {
    /// The next notification named `method` the server writes within `within`; others are
    /// skipped.
    pub fn notification(&mut self, method: &str, within: Duration) -> Option<Value> {
        let end = std::time::Instant::now() + within;
        loop {
            let left = end.checked_duration_since(std::time::Instant::now())?;
            let msg = self.rx.recv_timeout(left).ok()?;
            if msg.get("id").is_none() && msg["method"] == json!(method) {
                return Some(msg);
            }
        }
    }

    pub fn start(home: &Path, kind: &str, project: &str, cwd: &Path) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetos"));
        cmd.args(["mcp", "--kind", kind, "--project", project]);
        Self::spawn(cmd, home, cwd)
    }

    /// The `fleetos mcp` an agent running as `worker` starts: from its own config, which names
    /// no project and passes only the worker's inherited environment, or with `endpoint` as
    /// well, as the driver's own MCP config does.
    pub fn start_in_worker(
        home: &Path,
        kind: &str,
        cwd: &Path,
        worker: &str,
        endpoint: Option<&str>,
    ) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetos"));
        cmd.args(["mcp", "--kind", kind]);
        let mut env = vec![("FLEETOS_WORKER", worker), ("FLEETOS_MANAGED", "1")];
        env.extend(endpoint.map(|e| ("FLEETOS_ENDPOINT", e)));
        Self::spawn_with(cmd, home, cwd, &env)
    }

    /// Like `start`, with extra environment, such as the pane variables of a terminal.
    pub fn start_with_env(
        home: &Path,
        kind: &str,
        project: &str,
        cwd: &Path,
        env: &[(&str, &str)],
    ) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetos"));
        cmd.args(["mcp", "--kind", kind, "--project", project]);
        Self::spawn_with(cmd, home, cwd, env)
    }

    /// Like `start`, but with a shell between this process and `fleetos mcp`, as an agent that
    /// runs its MCP servers through a shell would have.
    pub fn start_under_shell(home: &Path, kind: &str, project: &str, cwd: &Path) -> Mcp {
        let mut cmd = Command::new("sh");
        // The trailing `:` keeps sh from exec-ing into fleetos, so sh stays the parent.
        cmd.args(["-c", "\"$0\" \"$@\"; :", env!("CARGO_BIN_EXE_fleetos")])
            .args(["mcp", "--kind", kind, "--project", project]);
        Self::spawn(cmd, home, cwd)
    }

    fn spawn(cmd: Command, home: &Path, cwd: &Path) -> Mcp {
        Self::spawn_with(cmd, home, cwd, &[])
    }

    fn spawn_with(mut cmd: Command, home: &Path, cwd: &Path, env: &[(&str, &str)]) -> Mcp {
        let mut child = cmd
            .current_dir(cwd)
            .env("FLEETOS_HOME", home)
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_HOPS")
            // A session's server is no worker's, even when the tests run in a worker's shell.
            .env_remove("FLEETOS_WORKER")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn fleetos mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut m = Mcp {
            child,
            stdin,
            rx,
            next: 1,
            init: Value::Null,
        };
        let init = m.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }),
        );
        assert_eq!(init["serverInfo"]["name"], json!("fleetos"));
        m.init = init;
        writeln!(
            m.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        )
        .expect("write");
        m
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        )
        .expect("write");
        loop {
            let msg = self
                .rx
                .recv_timeout(Duration::from_secs(120))
                .expect("mcp response");
            if msg["id"] == json!(id) {
                assert!(msg.get("error").is_none(), "{msg}");
                return msg["result"].clone();
            }
        }
    }

    /// Call a tool and return its result (the JSON in its text content), failing the test on a
    /// tool error.
    pub fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({ "name": name, "arguments": args }));
        assert_ne!(r["isError"], json!(true), "{name}: {r}");
        assert!(
            r.get("structuredContent").is_none(),
            "{name}: sent twice: {r}"
        );
        let text = r["content"][0]["text"].as_str().expect("text content");
        serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: not json ({e}): {text}"))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wait on a thread until a reply or error arrives, calling fleetos_wait up to `rounds` times.
pub fn wait_reply(m: &mut Mcp, thread: &Value, rounds: u32) -> Option<Value> {
    for _ in 0..rounds {
        let r = m.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 50 }));
        if let Some(msg) = r["messages"].as_array().and_then(|a| a.first()) {
            return Some(msg.clone());
        }
    }
    None
}

pub fn stop_daemon(home: &Path) {
    let pid = std::fs::read_to_string(home.join("fleetosd.lock")).expect("lock file holds the pid");
    let status = Command::new("kill").arg(pid.trim()).status().expect("kill");
    assert!(status.success(), "kill {pid}");
}

/// Stops the daemon whose pid is in `<home>/fleetosd.lock` when dropped, so a panicking test
/// cannot leak one. Create one for every test that starts a daemon. For a stop the test needs
/// mid-test, such as a restart, call `stop_daemon` directly.
pub struct DaemonGuard(std::path::PathBuf);

impl DaemonGuard {
    pub fn new(home: &Path) -> DaemonGuard {
        DaemonGuard(home.to_path_buf())
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("fleetosd.lock")) {
            let pid = pid.trim();
            // The daemon does not remove the lock file on exit, so the pid may be stale.
            if !pid.is_empty() && process_alive(pid) {
                let _ = Command::new("kill").arg(pid).status();
            }
        }
    }
}

fn process_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .status()
        .is_ok_and(|s| s.success())
}

/// Write an executable script, such as a stand-in agent CLI for `[programs]`.
pub fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// The signature GitHub makes over `text` (HMAC-SHA256).
pub fn sign(secret: &str, text: &str) -> String {
    use sha2::{Digest, Sha256};
    let pad = |x: u8| {
        let mut key = [0u8; 64];
        key[..secret.len()].copy_from_slice(secret.as_bytes());
        key.map(|b| b ^ x)
    };
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(text).finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize();
    format!("sha256={}", outer.iter().map(|b| format!("{b:02x}")).collect::<String>())
}
