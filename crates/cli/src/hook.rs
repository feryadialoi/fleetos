//! `fleetos hook --kind <kind> <event>`: run by an agent's hooks at turn boundaries (DESIGN.md
//! section 8). It asks fleetosd for this session's unread mail and hands it to the agent in the
//! form that agent's hook system reads.
//!
//! | kind | event | when | output |
//! |---|---|---|---|
//! | claude | idle | SessionStart and Stop, `async` + `asyncRewake` | mail on stderr, exit 2: wakes the idle session |
//! | claude | busy | UserPromptSubmit | mail on stdout, added to the prompt |
//! | codex | busy | UserPromptSubmit | `hookSpecificOutput.additionalContext` |
//! | codex | stop | Stop | `{"decision":"block","reason":...}`: the turn goes on |
//! | agy | stop | Stop | `{"decision":"continue","reason":...}`: the turn goes on |
//! | agy | active | PreInvocation | `{}`: marks the session busy, so fleetosd nudges its pane only while idle |
//! | pi, opencode | any, with `--json` | from their extension | the daemon's answer plus `text` |
//!
//! It never fails the agent's turn: no daemon, no endpoint or any error means no output, exit 0.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use fleetos_daemon::client::ClientError;
use fleetos_daemon::{Client, Paths, lineage, mailtext};
use fleetos_proto::AgentKind;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Event {
    /// A turn is starting: take the mail now and end any idle watch.
    Busy,
    /// A turn is ending: take the mail now.
    Stop,
    /// The session is idle: wait for mail.
    Idle,
    /// A model call is starting: mark the session busy, take no mail.
    Active,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Event::Busy => "busy",
            Event::Stop => "stop",
            Event::Idle => "idle",
            Event::Active => "active",
        }
    }
}

/// How long an `idle` hook keeps looking for its session: at SessionStart the agent may not
/// have started `fleetos mcp` yet.
const FIND_FOR: Duration = Duration::from_secs(30);

/// Bytes read from the end of a session transcript when looking for its model.
const TRANSCRIPT_TAIL: u64 = 256 * 1024;

/// Maximum hook stdin bytes buffered before draining the rest to sink.
const STDIN_CAP: u64 = 1024 * 1024;

/// How long to wait for hook stdin JSON before proceeding without it.
const STDIN_WAIT: Duration = Duration::from_millis(500);

pub async fn run(
    paths: Paths,
    kind: AgentKind,
    event: Event,
    as_json: bool,
    timeout_s: Option<u64>,
    model: Option<String>,
) -> ExitCode {
    let code = take(paths, kind, event, as_json, timeout_s, model).await;
    if event == Event::Active && !as_json {
        // agy reads a PreInvocation hook's stdout as JSON, whatever happened.
        println!("{{}}");
    }
    code
}

async fn take(
    paths: Paths,
    kind: AgentKind,
    event: Event,
    as_json: bool,
    timeout_s: Option<u64>,
    model: Option<String>,
) -> ExitCode {
    // Woken turns and workers are driven by fleetosd itself; their mail is their prompt.
    if std::env::var_os("FLEETOS_MANAGED").is_some() {
        return ExitCode::SUCCESS;
    }
    let explicit = clean_model(model.as_deref());
    let (mut title, mut session) = (None, None);
    let model = if explicit.is_some() {
        // Agents write the hook's input JSON to stdin; drain it so their write never fails with a
        // broken pipe.
        std::thread::spawn(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink()));
        explicit
    } else if matches!(kind, AgentKind::Claude | AgentKind::Codex | AgentKind::Agy) {
        let input = read_stdin_json().await;
        title = input.as_ref().and_then(|v| title_from_input(kind, v));
        // Antigravity's hook names no session that its CLI takes back.
        session = input.as_ref().filter(|_| kind != AgentKind::Agy).and_then(|v| v["session_id"].as_str().map(str::to_owned));
        input.and_then(|v| model_from_input(kind, &v))
    } else {
        std::thread::spawn(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink()));
        None
    };
    let pids = lineage::ancestry();
    if pids.is_empty() {
        return ExitCode::SUCCESS;
    }
    let client = Client::new(paths);
    let mut params = json!({ "pids": pids, "event": event.name(), "timeout_s": timeout_s });
    if let Some(model) = model {
        params["model"] = json!(model);
    }
    if let Some(title) = title {
        params["title"] = json!(title);
    }
    if let Some(session) = session {
        params["session"] = json!(session);
    }
    let started = Instant::now();
    let answer = loop {
        match client.call("nudge", params.clone()).await {
            Ok(v) => break v,
            Err(e) if event == Event::Idle && retryable(&e) && started.elapsed() < FIND_FOR => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(_) => return ExitCode::SUCCESS,
        }
    };
    if event == Event::Active {
        return ExitCode::SUCCESS;
    }
    let messages = answer["messages"].as_array().cloned().unwrap_or_default();
    let collapsed = answer["collapsed"].as_array().cloned().unwrap_or_default();
    if as_json {
        let mut out = answer;
        out["text"] = json!(if messages.is_empty() {
            String::new()
        } else {
            mailtext::text(&messages, &collapsed)
        });
        println!("{out}");
        return ExitCode::SUCCESS;
    }
    if messages.is_empty() {
        return ExitCode::SUCCESS;
    }
    let text = mailtext::text(&messages, &collapsed);
    match (kind, event) {
        (AgentKind::Claude, Event::Idle) => {
            eprintln!("{text}");
            ExitCode::from(2)
        }
        (AgentKind::Codex, Event::Busy) => {
            println!(
                "{}",
                json!({ "hookSpecificOutput": {
                    "hookEventName": "UserPromptSubmit",
                    "additionalContext": text,
                }})
            );
            ExitCode::SUCCESS
        }
        (AgentKind::Codex, Event::Stop) => {
            println!("{}", json!({ "decision": "block", "reason": text }));
            ExitCode::SUCCESS
        }
        (AgentKind::Agy, Event::Stop) => {
            println!("{}", json!({ "decision": "continue", "reason": text }));
            ExitCode::SUCCESS
        }
        _ => {
            println!("{text}");
            ExitCode::SUCCESS
        }
    }
}

fn clean_model(model: Option<&str>) -> Option<String> {
    model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
}

/// Read the hook's stdin JSON on a background thread (and keep draining any remainder so the
/// caller never gets a broken pipe). Never blocks for long if stdin is left open.
async fn read_stdin_json() -> Option<Value> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = Vec::new();
        let _ = stdin.by_ref().take(STDIN_CAP).read_to_end(&mut buf);
        let _ = tx.send(buf);
        let _ = std::io::copy(&mut stdin, &mut std::io::sink());
    });
    let bytes = tokio::time::timeout(STDIN_WAIT, rx).await.ok()?.ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The title Claude Code gave the session, from its transcript.
fn title_from_input(kind: AgentKind, input: &Value) -> Option<String> {
    let path = input["transcript_path"].as_str().filter(|_| kind == AgentKind::Claude)?;
    let title = |line: &str| {
        // The person's own title is written after the one Claude made.
        let key = ["customTitle", "aiTitle"].into_iter().find(|k| line.contains(&format!("\"{k}\"")))?;
        let v: Value = serde_json::from_str(line).ok()?;
        clean_model(v[key].as_str())
    };
    last_in_transcript(Path::new(path), TRANSCRIPT_TAIL, title)
}

/// Find the session's model from the hook's stdin JSON.
fn model_from_input(kind: AgentKind, input: &Value) -> Option<String> {
    match kind {
        AgentKind::Claude | AgentKind::Codex => {
            let path = input["transcript_path"].as_str()?;
            model_from_transcript(Path::new(path), kind)
        }
        AgentKind::Agy => {
            let from_transcript = input["transcriptPath"]
                .as_str()
                .and_then(|p| model_from_transcript(Path::new(p), kind));
            from_transcript
                .or_else(|| clean_model(input["modelName"].as_str()).filter(|m| m != "auto"))
        }
        _ => None,
    }
}

/// Read only the tail of a session transcript JSONL and return the last model recorded in it.
fn model_from_transcript(path: &Path, kind: AgentKind) -> Option<String> {
    model_from_transcript_tail(path, kind, TRANSCRIPT_TAIL)
}

fn model_from_transcript_tail(path: &Path, kind: AgentKind, max_bytes: u64) -> Option<String> {
    last_in_transcript(path, max_bytes, |line| model_from_line(kind, line))
}

/// What `find` gets of the last line it finds something in, within the last `max_bytes`.
fn last_in_transcript(path: &Path, max_bytes: u64, find: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.seek(SeekFrom::End(0)).ok()?;
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    // If we sought into the middle of the file, drop the leading partial line.
    let slice = if start > 0 {
        let pos = buf.iter().position(|&b| b == b'\n')?;
        &buf[pos + 1..]
    } else {
        &buf[..]
    };
    let tail = String::from_utf8_lossy(slice);
    for line in tail.rsplit('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(found) = find(line) {
            return Some(found);
        }
    }
    None
}

fn model_from_line(kind: AgentKind, line: &str) -> Option<String> {
    match kind {
        AgentKind::Claude => {
            if !line.contains("\"assistant\"") {
                return None;
            }
            let v: Value = serde_json::from_str(line).ok()?;
            (v["type"].as_str() == Some("assistant"))
                .then(|| clean_model(v.pointer("/message/model").and_then(Value::as_str)))
                .flatten()
        }
        AgentKind::Codex => {
            if !line.contains("\"turn_context\"") {
                return None;
            }
            let v: Value = serde_json::from_str(line).ok()?;
            (v["type"].as_str() == Some("turn_context"))
                .then(|| clean_model(v.pointer("/payload/model").and_then(Value::as_str)))
                .flatten()
        }
        AgentKind::Agy => {
            if !line.contains("\"PLANNER_RESPONSE\"") {
                return None;
            }
            let v: Value = serde_json::from_str(line).ok()?;
            (v["type"].as_str() == Some("PLANNER_RESPONSE"))
                .then(|| clean_model(v["model"].as_str()))
                .flatten()
        }
        _ => None,
    }
}

fn retryable(e: &ClientError) -> bool {
    match e {
        ClientError::Connect { .. } => true,
        ClientError::Rpc(r) => r.reason() == Some("no_endpoint"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_model_from_claude_transcript_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("claude.jsonl");
        // Shapes captured from a real `claude -p --model claude-haiku-5-5` transcript.
        let lines = [
            r#"{"type":"session-owner","sessionId":"37df75d5-bddc-4098-bd1e-d8a3992d8148"}"#,
            r#"{"type":"user","sessionId":"37df75d5-bddc-4098-bd1e-d8a3992d8148","message":{"role":"user","content":"ok"}}"#,
            r#"{"type":"assistant","message":{"id":"msg_011ChWkbxHT9ij7fsCdA54SC","type":"message","role":"assistant","model":"claude-haiku-5-5","stop_reason":"end_turn"}}"#,
            r#"{"type":"system","subtype":"stop_hook_summary","sessionId":"37df75d5-bddc-4098-bd1e-d8a3992d8148"}"#,
            r#"{"type":"cost-state","sessionId":"37df75d5-bddc-4098-bd1e-d8a3992d8148","totalCostUSD":0.001}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write");
        let input = json!({
            "session_id": "37df75d5-bddc-4098-bd1e-d8a3992d8148",
            "transcript_path": path,
            "hook_event_name": "Stop",
        });
        assert_eq!(
            model_from_input(AgentKind::Claude, &input).as_deref(),
            Some("claude-haiku-5-5")
        );

        // Switching model mid-session: the latest assistant line wins.
        let mut switched = lines.join("\n");
        switched.push('\n');
        switched.push_str(
            r#"{"type":"assistant","message":{"id":"msg_02","type":"message","role":"assistant","model":"claude-opus-5-5","stop_reason":"end_turn"}}"#,
        );
        switched.push('\n');
        std::fs::write(&path, switched).expect("write switched");
        assert_eq!(
            model_from_input(AgentKind::Claude, &input).as_deref(),
            Some("claude-opus-5-5")
        );
    }

    #[test]
    fn claude_transcript_without_assistant_line_has_no_model() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("early.jsonl");
        let lines = [
            r#"{"type":"session-owner","sessionId":"s1"}"#,
            r#"{"type":"user","sessionId":"s1","message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"attachment","sessionId":"s1"}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write");
        assert_eq!(model_from_transcript(&path, AgentKind::Claude), None);
    }

    #[test]
    fn reads_model_from_codex_rollout_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rollout.jsonl");
        // Shapes captured from a real `codex exec` rollout under ~/.codex/sessions.
        let before = [
            r#"{"timestamp":"2026-11-29T06:33:32.000Z","type":"session_meta","payload":{"id":"01a22602-411d-7653-8a65-9f4e4705ed81","model_provider":"openai"}}"#,
            r#"{"timestamp":"2026-11-29T06:33:33.000Z","type":"event_msg","payload":{"type":"task_started"}}"#,
        ];
        std::fs::write(&path, format!("{}\n", before.join("\n"))).expect("write");
        assert_eq!(model_from_transcript(&path, AgentKind::Codex), None);

        let lines = [
            before[0],
            before[1],
            r#"{"timestamp":"2026-11-29T06:33:36.138Z","type":"turn_context","payload":{"turn_id":"01a22602-4959-7bf2-8897-49b2354335f8","cwd":"/tmp/probe","model":"gpt-6-luna"}}"#,
            r#"{"timestamp":"2026-11-29T06:33:38.000Z","type":"event_msg","payload":{"type":"task_complete"}}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write");
        let input = json!({
            "session_id": "01a22602-411d-7653-8a65-9f4e4705ed81",
            "transcript_path": path,
            "hook_event_name": "Stop",
        });
        assert_eq!(
            model_from_input(AgentKind::Codex, &input).as_deref(),
            Some("gpt-6-luna")
        );
    }

    #[test]
    fn reads_model_from_agy_hook_input_and_transcript() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("transcript_full.jsonl");
        // Shapes captured from a real `agy --model gemini-3.8-flash-low -p` Stop hook.
        let lines = [
            r#"{"type":"USER_INPUT","step_index":0,"status":"DONE"}"#,
            r#"{"type":"PLANNER_RESPONSE","step_index":1,"model":"gemini-3.8-flash-low","status":"DONE"}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write");
        let input = json!({
            "conversationId": "6ed745db-a67d-4b89-819a-1529257df669",
            "hookEventName": "Stop",
            "modelName": "auto",
            "transcriptPath": path,
        });
        assert_eq!(
            model_from_input(AgentKind::Agy, &input).as_deref(),
            Some("gemini-3.8-flash-low")
        );

        // Without a planner response yet, a concrete modelName still works, while "auto" is ignored.
        std::fs::write(&path, "{\"type\":\"USER_INPUT\",\"step_index\":0}\n").expect("write");
        assert_eq!(model_from_input(AgentKind::Agy, &input), None);
        let concrete = json!({
            "hookEventName": "Stop",
            "modelName": "gemini-4-neon-high",
            "transcriptPath": path,
        });
        assert_eq!(
            model_from_input(AgentKind::Agy, &concrete).as_deref(),
            Some("gemini-4-neon-high")
        );
    }

    #[test]
    fn large_transcript_reads_only_the_tail() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("huge.jsonl");
        let mut f = File::create(&path).expect("create");
        // Put an assistant line at byte 0, then more than TRANSCRIPT_TAIL bytes of filler.
        writeln!(
            f,
            r#"{{"type":"assistant","message":{{"role":"assistant","model":"claude-old-1"}}}}"#
        )
        .expect("write head");
        let filler = format!(
            "{{\"type\":\"attachment\",\"pad\":\"{}\"}}\n",
            "x".repeat(1000)
        );
        let repeats = (TRANSCRIPT_TAIL as usize / filler.len()) + 32;
        for _ in 0..repeats {
            f.write_all(filler.as_bytes()).expect("write filler");
        }
        f.flush().expect("flush");
        drop(f);

        // The head assistant line is past TRANSCRIPT_TAIL, so tail-only reading must not see it.
        assert_eq!(model_from_transcript(&path, AgentKind::Claude), None);

        // Appending a new assistant line within the tail is found without reading from the start.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open append");
        writeln!(
            f,
            r#"{{"type":"assistant","message":{{"role":"assistant","model":"claude-new-2"}}}}"#
        )
        .expect("write tail");
        writeln!(f, r#"{{"type":"last-prompt","sessionId":"s1"}}"#).expect("write after");
        f.flush().expect("flush");
        assert_eq!(
            model_from_transcript(&path, AgentKind::Claude).as_deref(),
            Some("claude-new-2")
        );
    }
}
