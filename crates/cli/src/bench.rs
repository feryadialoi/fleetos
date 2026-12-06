//! `fleetos bench`: a developer measurement of what an agent to agent exchange costs.
//!
//! It starts a daemon on a temp home (never the user's), attaches two real `fleetos mcp`
//! processes over stdio, and reports:
//!
//! - the ask to reply round trip between them (p50, p95), as two tool calls on the asking side
//!   (`fleetos_ask`, then `fleetos_wait`) and as one (`fleetos_ask` with `wait_s`);
//! - the bytes of each tool result and of the `tools/list` answer, which is what every session
//!   pays in context.
//!
//! Timings depend on the machine; the byte counts do not.

use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// One `fleetos mcp` process, driven as an MCP client would.
struct Endpoint {
    _child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
}

type Res<T> = Result<T, String>;

impl Endpoint {
    async fn start(exe: &Path, home: &Path, kind: &str, cwd: &Path) -> Res<Endpoint> {
        let mut child = Command::new(exe)
            .args(["mcp", "--kind", kind, "--project", "bench"])
            .current_dir(cwd)
            .env("FLEETOS_HOME", home)
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_HOPS")
            .env_remove("FLEETOS_WORKER")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start fleetos mcp: {e}"))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let mut ep = Endpoint {
            _child: child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next: 1,
        };
        ep.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "fleetos-bench", "version": "0" } }),
        )
        .await?;
        ep.write(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await?;
        Ok(ep)
    }

    async fn write(&mut self, msg: &Value) -> Res<()> {
        let mut buf = msg.to_string().into_bytes();
        buf.push(b'\n');
        self.stdin
            .write_all(&buf)
            .await
            .map_err(|e| format!("write to fleetos mcp: {e}"))?;
        self.stdin.flush().await.map_err(|e| e.to_string())
    }

    /// One request; returns its `result`.
    async fn request(&mut self, method: &str, params: Value) -> Res<Value> {
        let id = self.next;
        self.next += 1;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(120), self.lines.next_line())
                .await
                .map_err(|_| format!("{method}: no answer in 120 s"))?
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("{method}: fleetos mcp closed its output"))?;
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["id"] == json!(id) {
                if let Some(e) = msg.get("error") {
                    return Err(format!("{method}: {e}"));
                }
                return Ok(msg["result"].clone());
            }
        }
    }

    /// Call a tool; returns the whole MCP result and the value the tool answered with.
    async fn tool(&mut self, name: &str, args: Value) -> Res<(Value, Value)> {
        let result = self
            .request("tools/call", json!({ "name": name, "arguments": args }))
            .await?;
        if result["isError"] == json!(true) {
            return Err(format!("{name}: {}", result["content"][0]["text"]));
        }
        let value = answer(&result);
        Ok((result, value))
    }
}

/// The value a tool answered with: `structuredContent` when the server sends it, else the JSON
/// in the text content.
fn answer(result: &Value) -> Value {
    match result.get("structuredContent") {
        Some(v) => v.clone(),
        None => result["content"][0]["text"]
            .as_str()
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or(Value::Null),
    }
}

/// Removes the temp home and stops its daemon, also when the bench fails half way.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("c").join("fleetosd.lock")) {
            let pid = pid.trim();
            if !pid.is_empty() {
                let _ = std::process::Command::new("kill").arg(pid).status();
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn size(sizes: &mut serde_json::Map<String, Value>, label: &str, result: &Value) {
    let text = result["content"][0]["text"].as_str().unwrap_or("");
    sizes.insert(
        label.to_owned(),
        json!({ "bytes": result.to_string().len(), "text_bytes": text.len() }),
    );
}

fn percentiles(mut ms: Vec<f64>) -> Value {
    ms.sort_by(f64::total_cmp);
    let at = |p: f64| -> f64 {
        if ms.is_empty() {
            return 0.0;
        }
        let rank = (p * ms.len() as f64).ceil() as usize;
        ms[rank.clamp(1, ms.len()) - 1]
    };
    let round = |v: f64| (v * 1000.0).round() / 1000.0;
    json!({ "p50_ms": round(at(0.50)), "p95_ms": round(at(0.95)) })
}

async fn measure(exe: &Path, root: &Path, rounds: u32) -> Res<Value> {
    let home = root.join("c");
    let cwd = root.join("bench");
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
    // A worker CLI that stays up and says nothing, for the control tools.
    let worker_sh = root.join("worker.sh");
    std::fs::write(&worker_sh, "#!/bin/sh\ncat >/dev/null\n").map_err(|e| e.to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&worker_sh, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            worker_sh.display()
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut a = Endpoint::start(exe, &home, "claude", &cwd).await?;
    let mut b = Endpoint::start(exe, &home, "codex", &cwd).await?;
    let b_name = b.tool("fleetos_whoami", json!({})).await?.1["name"]
        .as_str()
        .ok_or("whoami: no name")?
        .to_owned();

    let listed = a.request("tools/list", json!({})).await?;
    let tools = listed["tools"].as_array().cloned().unwrap_or_default();
    let description_chars: usize = tools.iter().map(describe_chars).sum();
    let tool_description_chars: usize = tools
        .iter()
        .map(|t| t["description"].as_str().map_or(0, |d| d.chars().count()))
        .sum();

    let mut sizes = serde_json::Map::new();
    let ask_text = "Which of 91, 97 and 99 is prime? Answer with the number only.";

    size(
        &mut sizes,
        "fleetos_whoami",
        &a.tool("fleetos_whoami", json!({})).await?.0,
    );
    size(
        &mut sizes,
        "fleetos_peers",
        &a.tool("fleetos_peers", json!({})).await?.0,
    );
    size(
        &mut sizes,
        "fleetos_send",
        &a.tool(
            "fleetos_send",
            json!({ "to": b_name, "text": "bench: the build is green" }),
        )
        .await?
        .0,
    );
    size(
        &mut sizes,
        "fleetos_inbox (1 message)",
        &b.tool("fleetos_inbox", json!({})).await?.0,
    );
    size(
        &mut sizes,
        "fleetos_inbox (empty)",
        &b.tool("fleetos_inbox", json!({})).await?.0,
    );
    let (r, sent) = a
        .tool("fleetos_ask", json!({ "to": b_name, "text": ask_text }))
        .await?;
    size(&mut sizes, "fleetos_ask", &r);
    let thread = sent["thread"].clone();
    size(
        &mut sizes,
        "fleetos_wait (pending)",
        &a.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 0 }))
            .await?
            .0,
    );
    let (r, got) = b.tool("fleetos_wait", json!({ "timeout_s": 10 })).await?;
    size(&mut sizes, "fleetos_wait (1 message)", &r);
    let ask_id = got["messages"][0]["id"].clone();
    size(
        &mut sizes,
        "fleetos_reply",
        &b.tool("fleetos_reply", json!({ "message_id": ask_id, "text": "97" }))
            .await?
            .0,
    );
    a.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 10 }))
        .await?;

    size(
        &mut sizes,
        "fleetos_status (no workers)",
        &a.tool("fleetos_status", json!({})).await?.0,
    );
    let (r, spawned) = a.tool("fleetos_spawn", json!({ "kind": "claude" })).await?;
    size(&mut sizes, "fleetos_spawn", &r);
    let worker = spawned["name"].clone();
    size(
        &mut sizes,
        "fleetos_status (1 worker)",
        &a.tool("fleetos_status", json!({})).await?.0,
    );
    let (r, dispatched) = a
        .tool(
            "fleetos_dispatch",
            json!({ "worker": worker, "prompt": "bench: list the files here" }),
        )
        .await?;
    size(&mut sizes, "fleetos_dispatch", &r);
    let task = dispatched["task"].clone();
    size(
        &mut sizes,
        "fleetos_watch",
        &a.tool(
            "fleetos_watch",
            json!({ "task": task, "since": 0, "timeout_s": 0 }),
        )
        .await?
        .0,
    );
    size(
        &mut sizes,
        "fleetos_cancel",
        &a.tool("fleetos_cancel", json!({ "task": task })).await?.0,
    );
    size(
        &mut sizes,
        "fleetos_kill",
        &a.tool("fleetos_kill", json!({ "worker": worker })).await?.0,
    );
    // The mail about that worker and task, so it is not in the way of the round trips.
    a.tool("fleetos_inbox", json!({})).await?;

    // Round trip, two calls on the asking side: fleetos_ask, then fleetos_wait on its thread.
    let mut two_calls = Vec::with_capacity(rounds as usize);
    for _ in 0..rounds {
        let t = Instant::now();
        let (_, sent) = a
            .tool("fleetos_ask", json!({ "to": b_name, "text": ask_text }))
            .await?;
        let (_, got) = b.tool("fleetos_wait", json!({ "timeout_s": 10 })).await?;
        b.tool(
            "fleetos_reply",
            json!({ "message_id": got["messages"][0]["id"], "text": "97" }),
        )
        .await?;
        let (_, back) = a
            .tool(
                "fleetos_wait",
                json!({ "thread": sent["thread"], "timeout_s": 10 }),
            )
            .await?;
        if back["messages"][0]["text"] != json!("97") {
            return Err(format!("round trip lost its reply: {back}"));
        }
        two_calls.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // The same exchange with one call on the asking side: fleetos_ask with wait_s.
    let mut one_call = Vec::with_capacity(rounds as usize);
    for _ in 0..rounds {
        let t = Instant::now();
        let asking = a.tool(
            "fleetos_ask",
            json!({ "to": b_name, "text": ask_text, "wait_s": 10 }),
        );
        let answering = async {
            let (_, got) = b.tool("fleetos_wait", json!({ "timeout_s": 10 })).await?;
            b.tool(
                "fleetos_reply",
                json!({ "message_id": got["messages"][0]["id"], "text": "97" }),
            )
            .await
        };
        let (asked, answered) = tokio::join!(asking, answering);
        answered?;
        let (r, back) = asked?;
        if back["messages"][0]["text"] != json!("97") {
            return Err(format!("fleetos_ask with wait_s lost its reply: {back}"));
        }
        one_call.push(t.elapsed().as_secs_f64() * 1000.0);
        size(&mut sizes, "fleetos_ask (wait_s, reply)", &r);
    }

    let total: usize = sizes
        .values()
        .filter_map(|v| v["bytes"].as_u64())
        .sum::<u64>() as usize;
    Ok(json!({
        "rounds": rounds,
        "round_trip": {
            "ask_then_wait": percentiles(two_calls),
            "ask_wait_s": percentiles(one_call),
        },
        "tools_list": {
            "bytes": listed.to_string().len(),
            "tools": tools.len(),
            "tool_description_chars": tool_description_chars,
            "description_chars": description_chars,
        },
        "tool_results": sizes,
        "tool_results_total_bytes": total,
    }))
}

/// `--wake <kind>`: asks that wake the real CLI of `kind` (from PATH, fast tier), each answered
/// by the woken agent. Three asks in a row, once with `[wake] warm_s = 0` (every ask a cold
/// one-shot turn) and once with the default warm_s (the second and third go to the warm
/// process). Each ask is timed from `fleetos_ask` to its reply, in one call (`wait_s`).
async fn measure_wake(exe: &Path, root: &Path, kind: &str) -> Res<Value> {
    let mut report = serde_json::Map::new();
    for (label, warm_s) in [("one_shot", 0), ("warm", 300)] {
        let home = root.join(format!("c{warm_s}"));
        let cwd = root.join(format!("w{warm_s}"));
        std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
        std::fs::write(
            home.join("config.toml"),
            format!("[wake]\nwarm_s = {warm_s}\n"),
        )
        .map_err(|e| e.to_string())?;
        // Stops this round's daemon (and with it any warm process) before the next round.
        struct Stop(PathBuf);
        impl Drop for Stop {
            fn drop(&mut self) {
                if let Ok(pid) = std::fs::read_to_string(self.0.join("fleetosd.lock")) {
                    let _ = std::process::Command::new("kill").arg(pid.trim()).status();
                }
            }
        }
        let _daemon = Stop(home.clone());
        let mut a = Endpoint::start(exe, &home, "pi", &cwd).await?;
        let mut ms = Vec::new();
        for n in 1..=3 {
            let t = Instant::now();
            let (_, back) = a
                .tool(
                    "fleetos_ask",
                    json!({ "to": kind, "tier": "fast", "wait_s": 50,
                            "text": format!("Bench ask {n}: reply with the word ok only.") }),
                )
                .await?;
            if back["messages"][0]["kind"] != json!("reply") {
                return Err(format!("{label} ask {n}: no reply in 50 s: {back}"));
            }
            ms.push((t.elapsed().as_secs_f64() * 1000.0).round());
        }
        report.insert(label.to_owned(), json!({ "warm_s": warm_s, "ask_ms": ms }));
    }
    Ok(json!({ "wake": kind, "results": report }))
}

/// Characters of description text in one tool: its own and its parameters'.
fn describe_chars(tool: &Value) -> usize {
    let own = tool["description"]
        .as_str()
        .map_or(0, |d| d.chars().count());
    let params = tool["inputSchema"]["properties"]
        .as_object()
        .map(|p| {
            p.values()
                .filter_map(|v| v["description"].as_str())
                .map(|d| d.chars().count())
                .sum::<usize>()
        })
        .unwrap_or(0);
    own + params
}

fn print_table(r: &Value) {
    println!("round trips: {}", r["rounds"]);
    if let Some(modes) = r["round_trip"].as_object() {
        for (mode, p) in modes {
            println!(
                "  {mode:<16} p50 {} ms   p95 {} ms",
                p["p50_ms"], p["p95_ms"]
            );
        }
    }
    let l = &r["tools_list"];
    println!(
        "tools/list: {} bytes, {} tools, {} description characters ({} with parameters)",
        l["bytes"], l["tools"], l["tool_description_chars"], l["description_chars"]
    );
    println!("tool results (bytes of the MCP result, bytes of its text):");
    if let Some(sizes) = r["tool_results"].as_object() {
        for (name, s) in sizes {
            println!("  {name:<28} {:>6} {:>6}", s["bytes"], s["text_bytes"]);
        }
    }
    println!("  {:<28} {:>6}", "total", r["tool_results_total_bytes"]);
}

pub async fn run(rounds: u32, wake: Option<String>, as_json: bool) -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("fleetos: {e}");
            return ExitCode::FAILURE;
        }
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    // Short and under /tmp: a unix socket path has a length limit.
    let root = PathBuf::from(format!("/tmp/fleetos-bench-{}-{stamp}", std::process::id()));
    let guard = Home(root.clone());
    let report = match &wake {
        Some(kind) => measure_wake(&exe, &root, kind).await,
        None => measure(&exe, &root, rounds).await,
    };
    drop(guard);
    match report {
        Ok(r) if wake.is_some() => {
            println!("{r}");
            ExitCode::SUCCESS
        }
        Ok(r) if as_json => {
            println!("{r}");
            ExitCode::SUCCESS
        }
        Ok(r) => {
            print_table(&r);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fleetos bench: {e}");
            ExitCode::FAILURE
        }
    }
}
