//! Phase 2 matrix (DESIGN.md section 14): a real agent of kind A, with `fleetos mcp` attached for
//! this run, asks kind B. No B is live, so fleetosd wakes a real B headless and posts its final
//! text back. Every agent here is the real CLI on this machine; nothing is mocked.
//!
//! It costs model tokens and needs every CLI logged in, so it is opt-in:
//!
//!     FLEETOS_MATRIX_CONFIG=path/to/config.toml cargo test -p fleetos --test matrix -- --ignored --nocapture
//!
//! The config gives the `fast` tier per kind (and `[programs]` paths); senders use the same tier.
//! FLEETOS_MATRIX_SENDERS / FLEETOS_MATRIX_TARGETS (comma lists) narrow the run.
//! FLEETOS_MATRIX_REGISTERED (comma list, such as agy,pi) names kinds whose own MCP config has
//! `fleetos mcp`; agy and pi can be senders only when listed there.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleetos_adapters::{McpAttach, WakeRequest, build, supports_mcp_attach};
use fleetos_proto::AgentKind;
use serde_json::Value;

fn kinds(var: &str, default: &[AgentKind]) -> Vec<AgentKind> {
    match std::env::var(var) {
        Ok(v) if !v.is_empty() => v
            .split(',')
            .map(|k| k.trim().parse().unwrap_or_else(|e| panic!("{var}: {e}")))
            .collect(),
        _ => default.to_vec(),
    }
}

/// `[tiers.<kind>] fast` and `[programs]` from the matrix config, read with the toml the
/// daemon will parse, so senders and woken targets use the same models.
fn fast_model(cfg: &toml::Table, kind: AgentKind) -> Option<String> {
    cfg.get("tiers")?
        .get(kind.as_str())?
        .get("fast")?
        .get("model")?
        .as_str()
        .map(str::to_owned)
}

fn program(cfg: &toml::Table, kind: AgentKind) -> String {
    cfg.get("programs")
        .and_then(|p| p.get(kind.as_str()))
        .and_then(|p| p.as_str())
        .unwrap_or(kind.as_str())
        .to_owned()
}

struct PairResult {
    pair: String,
    ok: bool,
    detail: String,
    secs: u64,
}

fn log(home: &Path) -> Vec<Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["log", "--limit", "500"])
        .env("FLEETOS_HOME", home)
        .output()
        .expect("fleetos log");
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn run_pair(home: &Path, root: &Path, cfg: &toml::Table, a: AgentKind, b: AgentKind) -> PairResult {
    let started = Instant::now();
    let pair = format!("{a} -> {b}");
    let project = format!("m-{a}-{b}");
    let cwd = root.join(&project);
    std::fs::create_dir_all(&cwd).expect("pair dir");
    let token = format!("tok-{a}-{b}-{}", std::process::id());
    let prompt = format!(
        "Use the fleetos tools. Call fleetos_ask with to=\"{b}@{project}\" and \
         text=\"Reply with exactly this token and nothing else: {token}\". Then call fleetos_wait \
         with the thread id it returned and timeout_s 50; if the result is pending, call fleetos_wait \
         again the same way, at most 6 times. Finish with one line: GOT <text of the reply>"
    );
    let env = vec![("FLEETOS_HOME".to_owned(), home.display().to_string())];
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    let model = fast_model(cfg, a);
    let inv = build(&WakeRequest {
        kind: a,
        prompt: &prompt,
        resume: None,
        new_session: None,
        model: model.as_deref().or(match a {
            AgentKind::Claude => Some("claude-haiku-5-5"),
            _ => None,
        }),
        effort: None,
        mcp: Some(McpAttach { exe, env: &env }),
    });
    let mut child = Command::new(program(cfg, a))
        .args(&inv.args)
        .envs(inv.env.iter().cloned())
        .envs(env.iter().cloned())
        .current_dir(&cwd)
        .env("PWD", &cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sender");
    // Drain both pipes while the sender runs: pi writes more than a pipe buffer holds and
    // blocks forever if nobody reads.
    let drain = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_reader = drain(
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn std::io::Read + Send>),
    );
    let err_reader = drain(
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn std::io::Read + Send>),
    );
    let deadline = Instant::now() + Duration::from_secs(480);
    let status = loop {
        if let Some(s) = child.try_wait().expect("wait") {
            break Some(s);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let out_bytes = out_reader.join().unwrap_or_default();
    let err_bytes = err_reader.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&out_bytes);
    let stderr = String::from_utf8_lossy(&err_bytes);
    let _ = std::fs::write(cwd.join("sender.stdout"), &out_bytes);
    let _ = std::fs::write(cwd.join("sender.stderr"), &err_bytes);

    // The daemon's log is the source of truth: an ask from an A endpoint in this pair's project,
    // answered on the same thread by a B endpoint whose text holds the token.
    let msgs = log(home);
    let ask = msgs.iter().find(|m| {
        m["kind"] == "ask"
            && m["from"]
                .as_str()
                .is_some_and(|f| f.starts_with(&format!("{a}.{project}.")))
    });
    let reply = ask.and_then(|ask| {
        msgs.iter().find(|m| {
            m["thread"] == ask["thread"]
                && m["kind"] == "reply"
                && m["from"]
                    .as_str()
                    .is_some_and(|f| f.starts_with(&format!("{b}.{project}.")))
        })
    });
    let error = ask.and_then(|ask| {
        msgs.iter()
            .find(|m| m["thread"] == ask["thread"] && m["kind"] == "error")
            .and_then(|m| m["body"]["text"].as_str())
    });
    let secs = started.elapsed().as_secs();
    match (ask, reply) {
        (None, _) => PairResult {
            pair,
            ok: false,
            secs,
            detail: format!(
                "sender never asked (exit {status:?}). stdout: {} stderr: {}",
                tail(&stdout),
                tail(&stderr)
            ),
        },
        (Some(_), None) => PairResult {
            pair,
            ok: false,
            secs,
            detail: format!("no reply from {b}: {}", error.unwrap_or("none yet")),
        },
        (Some(_), Some(r)) => {
            let text = r["body"]["text"].as_str().unwrap_or("");
            let got = stdout.contains(&token);
            PairResult {
                pair,
                ok: text.contains(&token),
                secs,
                detail: format!(
                    "reply {:?} from {}; sender printed token: {got}",
                    text,
                    r["from"].as_str().unwrap_or("?")
                ),
            }
        }
    }
}

fn tail(s: &str) -> String {
    let t: Vec<char> = s.trim().chars().collect();
    t[t.len().saturating_sub(300)..].iter().collect()
}

#[test]
#[ignore = "runs real agent CLIs and spends tokens"]
fn every_sender_wakes_every_target() {
    let cfg_path = std::env::var("FLEETOS_MATRIX_CONFIG").expect("set FLEETOS_MATRIX_CONFIG");
    let cfg_text = std::fs::read_to_string(&cfg_path).expect("read matrix config");
    let cfg: toml::Table = toml::from_str(&cfg_text).expect("parse matrix config");

    // Short path: macOS caps unix socket paths at 104 bytes.
    let dir = tempfile::Builder::new()
        .prefix("cm")
        .tempdir_in(std::env::var("FLEETOS_MATRIX_DIR").unwrap_or_else(|_| "/tmp".into()))
        .expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), &cfg_text).expect("config");
    let _guard = common::DaemonGuard::new(&home);
    let root = dir.path().join("p");

    let registered = kinds("FLEETOS_MATRIX_REGISTERED", &[]);
    let senders: Vec<AgentKind> = kinds("FLEETOS_MATRIX_SENDERS", &AgentKind::ALL)
        .into_iter()
        .filter(|k| {
            let ok = supports_mcp_attach(*k) || registered.contains(k);
            if !ok {
                eprintln!("skip sender {k}: needs fleetos mcp in its own MCP config and FLEETOS_MATRIX_REGISTERED");
            }
            ok
        })
        .collect();
    let targets = kinds("FLEETOS_MATRIX_TARGETS", &AgentKind::ALL);
    let pairs: Vec<(AgentKind, AgentKind)> = senders
        .iter()
        .flat_map(|a| {
            targets
                .iter()
                .filter(move |b| *b != a)
                .map(move |b| (*a, *b))
        })
        .collect();

    let queue = Arc::new(Mutex::new(pairs.clone()));
    let results = Arc::new(Mutex::new(Vec::new()));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let (queue, results) = (queue.clone(), results.clone());
            let (home, root, cfg) = (home.clone(), root.clone(), cfg.clone());
            std::thread::spawn(move || {
                loop {
                    let next = queue.lock().expect("queue").pop();
                    let Some((a, b)) = next else { break };
                    let r = run_pair(&home, &root, &cfg, a, b);
                    eprintln!(
                        "[{}] {} ({}s): {}",
                        if r.ok { "ok" } else { "FAIL" },
                        r.pair,
                        r.secs,
                        r.detail
                    );
                    results.lock().expect("results").push(r);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().expect("worker");
    }

    let results = results.lock().expect("results");
    let passed = results.iter().filter(|r| r.ok).count();
    if passed != pairs.len() {
        eprintln!(
            "kept {} for inspection (sender.stdout per pair)",
            dir.keep().display()
        );
    }
    eprintln!("\nmatrix: {passed}/{} pairs passed", results.len());
    assert_eq!(passed, pairs.len(), "failed pairs listed above");
}

mod common;

/// Decision 2 against the real CLIs: a bare kind wakes a fresh session; asking that endpoint
/// again by name resumes the same session, so the agent still knows what it was told.
/// The asker is a `fleetos mcp` driven by this test; the woken side is the real CLI.
#[test]
#[ignore = "runs real agent CLIs and spends tokens"]
fn named_endpoint_resumes_its_session() {
    let cfg_path = std::env::var("FLEETOS_MATRIX_CONFIG").expect("set FLEETOS_MATRIX_CONFIG");
    let cfg_text = std::fs::read_to_string(&cfg_path).expect("read matrix config");
    let dir = tempfile::Builder::new()
        .prefix("cr")
        .tempdir_in(std::env::var("FLEETOS_MATRIX_DIR").unwrap_or_else(|_| "/tmp".into()))
        .expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), &cfg_text).expect("config");
    let _guard = common::DaemonGuard::new(&home);

    let targets = kinds("FLEETOS_MATRIX_TARGETS", &AgentKind::ALL);
    let handles: Vec<_> = targets
        .into_iter()
        .map(|b| {
            let (home, root) = (home.clone(), dir.path().to_path_buf());
            std::thread::spawn(move || {
                let project = format!("r-{b}");
                let cwd = root.join(&project);
                std::fs::create_dir_all(&cwd).expect("dir");
                // The asker's kind must differ from the target, or `b@project` resolves to itself.
                let asker = if b == AgentKind::Claude { "codex" } else { "claude" };
                let mut me = common::Mcp::start(&home, asker, &project, &cwd);
                let word = format!("heron{}", std::process::id() % 1000);
                let first = me.tool(
                    "fleetos_ask",
                    serde_json::json!({ "to": format!("{b}@{project}"),
                        "text": format!("Remember the code word {word}. Reply with exactly: OK") }),
                );
                let Some(r1) = common::wait_reply(&mut me, &first["thread"], 6) else {
                    return (b, false, "no first reply".to_owned());
                };
                let name = r1["from"].as_str().unwrap_or("").to_owned();
                if r1["kind"] != "reply" {
                    return (b, false, format!("first: {}", r1["text"]));
                }
                let second = me.tool(
                    "fleetos_ask",
                    serde_json::json!({ "to": name,
                        "text": "What was the code word I asked you to remember? Reply with only the word." }),
                );
                let Some(r2) = common::wait_reply(&mut me, &second["thread"], 6) else {
                    return (b, false, "no second reply".to_owned());
                };
                let text = r2["text"].as_str().unwrap_or("").to_owned();
                let ok = r2["from"] == r1["from"] && text.to_lowercase().contains(&word);
                (b, ok, format!("{name} answered {text:?}"))
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("thread"))
        .collect();
    for (b, ok, detail) in &results {
        eprintln!("[{}] resume {b}: {detail}", if *ok { "ok" } else { "FAIL" });
    }
    let passed = results.iter().filter(|r| r.1).count();
    eprintln!("\nresume: {passed}/{} kinds passed", results.len());
    if passed != results.len() || std::env::var_os("FLEETOS_MATRIX_KEEP").is_some() {
        eprintln!("kept {} for inspection", dir.keep().display());
    }
    assert_eq!(passed, results.len());
}
