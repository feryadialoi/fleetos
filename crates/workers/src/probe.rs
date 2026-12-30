//! Ask an ACP agent whether it can open a session here, and which models it offers. No prompt is
//! sent, so no model is used.

use std::process::Stdio;
use std::time::Duration;

use fleetos_proto::agent::Agent;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{acp, str_at};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probed {
    /// Its models as (id, name), when it lets one be chosen.
    pub models: Vec<(String, String)>,
    /// The one it runs when none is chosen.
    pub model: Option<String>,
}

/// Start `program` as `agent` says, open a session in an empty folder and end it again.
pub async fn probe(agent: &Agent, program: &str, env: &[(String, String)], bound: Duration) -> Result<Probed, String> {
    let dir = std::env::temp_dir().join(format!("fleetos-probe-{}-{program:x}", std::process::id(), program = hash(program)));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&agent.acp.args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(&dir)
        .env("PWD", &dir)
        .env("FLEETOS_MANAGED", "1")
        .env_remove("FLEETOS_WORKER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("cannot start {program}: {e}"))?;
    let group = child.id();
    let got = match tokio::time::timeout(bound, ask(&mut child, &dir)).await {
        Ok(got) => got,
        Err(_) => Err(format!("it did not open a session in {} s", bound.as_secs())),
    };
    #[cfg(unix)]
    crate::kill_group(group, rustix::process::Signal::KILL);
    let _ = child.kill().await;
    got
}

fn hash(text: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

async fn ask(child: &mut tokio::process::Child, dir: &std::path::Path) -> Result<Probed, String> {
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
    let calls = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": acp::hello() }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": dir, "mcpServers": [] } }),
    ];
    let mut last = Value::Null;
    for call in calls {
        stdin.write_all(format!("{call}\n").as_bytes()).await.map_err(|_| "it ended at once")?;
        stdin.flush().await.map_err(|e| e.to_string())?;
        last = loop {
            let line = lines.next_line().await.map_err(|e| e.to_string())?.ok_or("it ended without opening a session")?;
            // Some print a banner first.
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else { continue };
            if msg["id"] == call["id"] && msg.get("method").is_none() {
                break msg;
            }
        };
        if let Some(e) = last.get("error").filter(|e| !e.is_null()) {
            return Err(str_at(e, "/message").map_or_else(|| e.to_string(), str::to_owned));
        }
    }
    Ok(Probed { models: acp::models_of(&last), model: acp::session_model(&last) })
}
