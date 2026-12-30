//! Wake adapters, DESIGN.md section 6: one headless turn of an agent CLI.
//!
//! `build` turns a [`WakeRequest`] into the exact argv for that CLI; `parse` turns its stdout
//! into the final assistant text and the session id to resume next time. Both are pure, so the
//! daemon owns process spawning, timeouts and concurrency.
//!
//! Every flag here was checked against the CLI's `--help` on 2026-11-27 and every output shape
//! against a real run (fixtures in `tests/fixtures`): claude 2.x, codex-cli 0.172.0, agy, opencode, pi,
//! agentos 0.1.43.

use std::path::Path;

use fleetos_proto::AgentKind;
use fleetos_proto::agent::Tools;
use serde_json::{Value, json};

/// Attach the fleetos MCP server to the woken turn, so it can ask other agents mid-turn.
#[derive(Debug, Clone)]
pub struct McpAttach<'a> {
    pub exe: &'a Path,
    /// Env the MCP server needs (FLEETOS_HOME, FLEETOS_ENDPOINT, FLEETOS_HOPS). Some CLIs do not pass
    /// their own env through to MCP servers, so it is set explicitly where the CLI allows.
    pub env: &'a [(String, String)],
}

#[derive(Debug, Clone)]
pub struct WakeRequest<'a> {
    pub kind: AgentKind,
    pub prompt: &'a str,
    /// Session to resume. `None` starts a fresh one.
    pub resume: Option<&'a str>,
    /// Id to give a fresh session, for CLIs that accept one (claude, pi).
    pub new_session: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub mcp: Option<McpAttach<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    /// Extra env for the CLI process itself.
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub text: String,
    pub session: Option<String>,
}

/// The tokens a woken turn used, as its CLI reports them, counted as the workers count a
/// task's (`fleetos_workers::Usage`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Usage {
    /// Input tokens that did not come through the prompt cache.
    pub input_tokens: u64,
    /// Output tokens, reasoning included.
    pub output_tokens: u64,
    /// Input tokens read from or written to the prompt cache.
    pub cached_tokens: u64,
    pub cost_usd: Option<f64>,
    /// The model that answered, where the output names it.
    pub model: Option<String>,
}

impl Usage {
    fn add(&mut self, more: Usage) {
        self.input_tokens += more.input_tokens;
        self.output_tokens += more.output_tokens;
        self.cached_tokens += more.cached_tokens;
        self.cost_usd = match (self.cost_usd, more.cost_usd) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        if self.model.is_none() {
            self.model = more.model;
        }
    }
}

/// Whether this kind's CLI can load an MCP server for one session only.
/// agy and pi read MCP servers only from their user config (`agy mcp add`, `pi mcp add`); see
/// [`mcp_from_user_config`].
pub fn supports_mcp_attach(kind: AgentKind) -> bool {
    kind.agent().tools == Tools::Session
}

/// Kinds whose fleetos tools come from the user's own MCP config. For these, `McpAttach` only
/// switches on what that config needs: pi's MCP extension, which pi settings may disable.
pub fn mcp_from_user_config(kind: AgentKind) -> bool {
    kind.agent().tools == Tools::Own
}

/// Whether a fresh session can be given an id up front.
pub fn accepts_session_id(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Claude | AgentKind::Pi)
}

fn s(v: &str) -> String {
    v.to_owned()
}

fn toml_str(v: &str) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
}

pub fn build(req: &WakeRequest<'_>) -> Invocation {
    let mut args: Vec<String> = Vec::new();
    let mut env = Vec::new();
    let program = req.kind.as_str().to_owned();
    match req.kind {
        AgentKind::Claude => {
            args.extend([s("-p"), s("--output-format"), s("json")]);
            if let Some(m) = req.model {
                args.extend([s("--model"), s(m)]);
            }
            if let Some(e) = req.effort {
                args.extend([s("--effort"), s(e)]);
            }
            match (req.resume, req.new_session) {
                (Some(id), _) => args.extend([s("--resume"), s(id)]),
                (None, Some(id)) => args.extend([s("--session-id"), s(id)]),
                (None, None) => {}
            }
            if let Some(mcp) = &req.mcp {
                let env: serde_json::Map<String, Value> =
                    mcp.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
                let cfg = json!({ "mcpServers": { "fleetos": {
                    "command": mcp.exe.display().to_string(),
                    "args": ["mcp", "--kind", "claude"],
                    "env": env,
                }}});
                args.extend([s("--mcp-config"), cfg.to_string()]);
                args.extend([s("--allowedTools"), s("mcp__fleetos")]);
            }
            // --mcp-config and --allowedTools take several values; `--` ends them.
            args.extend([s("--"), s(req.prompt)]);
        }
        AgentKind::Codex => {
            args.extend([s("exec")]);
            if let Some(id) = req.resume {
                args.extend([s("resume"), s(id)]);
            }
            // Woken turns answer questions; they do not edit the workspace.
            args.extend([s("--json"), s("--skip-git-repo-check")]);
            if req.resume.is_none() {
                args.extend([s("-s"), s("read-only")]);
            }
            if let Some(m) = req.model {
                args.extend([s("-m"), s(m)]);
            }
            if let Some(e) = req.effort {
                args.extend([s("-c"), format!("model_reasoning_effort={}", toml_str(e))]);
            }
            if let Some(mcp) = &req.mcp {
                let envs: Vec<String> = mcp
                    .env
                    .iter()
                    .map(|(k, v)| format!("{k}={}", toml_str(v)))
                    .collect();
                args.extend([
                    s("-c"),
                    format!(
                        "mcp_servers.fleetos.command={}",
                        toml_str(&mcp.exe.display().to_string())
                    ),
                    s("-c"),
                    s(r#"mcp_servers.fleetos.args=["mcp","--kind","codex"]"#),
                    s("-c"),
                    format!("mcp_servers.fleetos.env={{{}}}", envs.join(",")),
                    // exec runs with approval policy `never`, which otherwise rejects every MCP call.
                    s("-c"),
                    s(r#"mcp_servers.fleetos.default_tools_approval_mode="approve""#),
                ]);
            }
            args.push(s(req.prompt));
        }
        AgentKind::Agy => {
            // -p takes the prompt as its value.
            args.extend([s("-p"), s(req.prompt), s("--output-format"), s("json")]);
            if let Some(m) = req.model {
                args.extend([s("--model"), s(m)]);
            }
            if let Some(e) = req.effort {
                args.extend([s("--effort"), s(e)]);
            }
            if let Some(id) = req.resume {
                args.extend([s("--conversation"), s(id)]);
            }
            if req.mcp.is_some() {
                // Headless agy auto-denies the "mcp" permission. --settings applies to this
                // session only and is never saved; `mcp(fleetos)` alone does not match the tools.
                let settings = json!({ "permissions": { "allow": ["mcp(fleetos/*)"] } });
                args.extend([s("--settings"), settings.to_string()]);
            }
        }
        AgentKind::Opencode => {
            args.extend([s("run"), s("--format"), s("json")]);
            if req.mcp.is_some() {
                // The shared background service never sees OPENCODE_CONFIG_CONTENT; a private
                // server started for this run does.
                args.push(s("--standalone"));
            }
            if let Some(m) = req.model {
                args.extend([s("-m"), s(m)]);
            }
            if let Some(id) = req.resume {
                args.extend([s("--session"), s(id)]);
            }
            if let Some(mcp) = &req.mcp {
                let environment: serde_json::Map<String, Value> =
                    mcp.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
                let cfg = json!({ "mcp": { "fleetos": {
                    "type": "local",
                    "command": [mcp.exe.display().to_string(), "mcp", "--kind", "opencode"],
                    "environment": environment,
                }}});
                env.push((s("OPENCODE_CONFIG_CONTENT"), cfg.to_string()));
            }
            args.push(s(req.prompt));
        }
        // Its tools ask, and nobody is there to answer in a woken turn, so what is not allowed by
        // its own configuration does not run.
        AgentKind::Agentos => {
            args.extend([s("run"), s("--output-format"), s("json")]);
            if let Some(m) = req.model {
                args.extend([s("--model"), s(m)]);
            }
            if let Some(id) = req.resume {
                args.extend([s("--session"), s(id)]);
            }
            args.extend([s("--"), s(req.prompt)]);
        }
        AgentKind::Pi => {
            args.extend([s("-p"), s("--mode"), s("json")]);
            if let Some(m) = req.model {
                // pi takes thinking level as a model suffix: provider/id:high
                let m = match req.effort {
                    Some(e) if !m.contains(':') => format!("{m}:{e}"),
                    _ => m.to_owned(),
                };
                args.extend([s("--model"), m]);
            }
            if let Some(id) = req.resume.or(req.new_session) {
                args.extend([s("--session-id"), s(id)]);
            }
            if req.mcp.is_some() {
                // `"extensions": ["-builtin:mcp"]` in pi settings turns MCP off; -e turns it on
                // for this run only. The fleetos server itself comes from ~/.pi/agent/mcp.json.
                args.extend([s("-e"), s("builtin:mcp")]);
            }
            args.push(s(req.prompt));
        }
        // An agent without a command for one turn is woken through its driver instead.
        _ => args.push(s(req.prompt)),
    }
    Invocation { program, args, env }
}

fn json_lines(stdout: &str) -> impl Iterator<Item = Value> + '_ {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr).and_then(Value::as_str)
}

fn nonempty(text: String, what: &str) -> Result<String, String> {
    let t = text.trim().to_owned();
    if t.is_empty() {
        Err(format!("{what}: no assistant text in output"))
    } else {
        Ok(t)
    }
}

/// Parse a finished run. `Err` carries the CLI's own error text where it gave one.
pub fn parse(kind: AgentKind, stdout: &str) -> Result<Outcome, String> {
    match kind {
        AgentKind::Claude => {
            let v: Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("claude: output is not json: {e}"))?;
            let text = str_at(&v, "/result").unwrap_or("").to_owned();
            if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                return Err(format!("claude: {text}"));
            }
            Ok(Outcome {
                text: nonempty(text, "claude")?,
                session: str_at(&v, "/session_id").map(str::to_owned),
            })
        }
        AgentKind::Codex => {
            let mut session = None;
            let mut text = None;
            let mut errors = Vec::new();
            for ev in json_lines(stdout) {
                match str_at(&ev, "/type") {
                    Some("thread.started") => {
                        session = str_at(&ev, "/thread_id").map(str::to_owned)
                    }
                    Some("item.completed")
                        if str_at(&ev, "/item/type") == Some("agent_message") =>
                    {
                        text = str_at(&ev, "/item/text").map(str::to_owned);
                    }
                    Some("error") => {
                        errors.push(str_at(&ev, "/message").unwrap_or("error").to_owned())
                    }
                    Some("turn.failed") => errors.push(
                        str_at(&ev, "/error/message")
                            .unwrap_or("turn failed")
                            .to_owned(),
                    ),
                    _ => {}
                }
            }
            match text {
                Some(t) => Ok(Outcome {
                    text: nonempty(t, "codex")?,
                    session,
                }),
                None if !errors.is_empty() => Err(format!("codex: {}", errors.join("; "))),
                None => Err("codex: no agent_message in output".into()),
            }
        }
        AgentKind::Agy => {
            let v: Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("agy: output is not json: {e}"))?;
            let status = str_at(&v, "/status").unwrap_or("");
            if status != "SUCCESS" {
                return Err(format!(
                    "agy: status {status}: {}",
                    str_at(&v, "/response").unwrap_or("")
                ));
            }
            Ok(Outcome {
                text: nonempty(str_at(&v, "/response").unwrap_or("").to_owned(), "agy")?,
                session: str_at(&v, "/conversation_id").map(str::to_owned),
            })
        }
        // One event per line; the last is the result.
        AgentKind::Agentos => {
            let v = json_lines(stdout)
                .filter(|v| str_at(v, "/type") == Some("result"))
                .last()
                .ok_or("agentos: no result in output")?;
            if let Some(e) = str_at(&v, "/error") {
                return Err(format!("agentos: {e}"));
            }
            Ok(Outcome {
                text: nonempty(str_at(&v, "/text").unwrap_or("").to_owned(), "agentos")?,
                session: str_at(&v, "/session_id").map(str::to_owned),
            })
        }
        AgentKind::Opencode => {
            let mut session = None;
            let mut last_msg: Option<String> = None;
            let mut text = String::new();
            let mut errors = Vec::new();
            for ev in json_lines(stdout) {
                if session.is_none() {
                    session = str_at(&ev, "/sessionID").map(str::to_owned);
                }
                match str_at(&ev, "/type") {
                    Some("text") => {
                        // Keep only the last assistant message's text, not earlier steps' notes.
                        let msg = str_at(&ev, "/part/messageID").map(str::to_owned);
                        if msg != last_msg {
                            text.clear();
                            last_msg = msg;
                        }
                        text.push_str(str_at(&ev, "/part/text").unwrap_or(""));
                    }
                    Some("error") => errors.push(
                        str_at(&ev, "/error/message")
                            .or_else(|| str_at(&ev, "/error/data/message"))
                            .unwrap_or("error")
                            .to_owned(),
                    ),
                    _ => {}
                }
            }
            if !errors.is_empty() && text.trim().is_empty() {
                return Err(format!("opencode: {}", errors.join("; ")));
            }
            Ok(Outcome {
                text: nonempty(text, "opencode")?,
                session,
            })
        }
        AgentKind::Pi => {
            let mut session = None;
            let mut last: Option<Value> = None;
            for ev in json_lines(stdout) {
                match str_at(&ev, "/type") {
                    Some("session") => session = str_at(&ev, "/id").map(str::to_owned),
                    Some("message_end") if str_at(&ev, "/message/role") == Some("assistant") => {
                        last = ev.get("message").cloned();
                    }
                    _ => {}
                }
            }
            let msg = last.ok_or_else(|| "pi: no assistant message in output".to_owned())?;
            if str_at(&msg, "/stopReason") == Some("error") {
                return Err(format!(
                    "pi: {}",
                    str_at(&msg, "/errorMessage").unwrap_or("error")
                ));
            }
            let text: String = msg
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|b| str_at(b, "/type") == Some("text"))
                        .filter_map(|b| str_at(b, "/text"))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            Ok(Outcome {
                text: nonempty(text, "pi")?,
                session,
            })
        }        _ => Err(format!("{kind}: it has no command for one turn")),
    }
}

fn count(v: &Value, ptr: &str) -> u64 {
    v.pointer(ptr).and_then(Value::as_u64).unwrap_or(0)
}

/// The usage a run's output reports, a failed run's too. `None` when it reports none. Each
/// shape was read from a real run of the CLI on 2026-11-30 (`tests/fixtures/*.ok.out`).
pub fn usage(kind: AgentKind, stdout: &str) -> Option<Usage> {
    let mut sum: Option<Usage> = None;
    let mut add = |more: Usage| match &mut sum {
        Some(s) => s.add(more),
        None => sum = Some(more),
    };
    match kind {
        // One document. Thinking is inside output_tokens; modelUsage names the model.
        AgentKind::Claude => {
            let v: Value = serde_json::from_str(stdout.trim()).ok()?;
            let u = v.get("usage")?;
            let models = v.get("modelUsage").and_then(Value::as_object);
            add(Usage {
                input_tokens: count(u, "/input_tokens"),
                output_tokens: count(u, "/output_tokens"),
                cached_tokens: count(u, "/cache_read_input_tokens")
                    + count(u, "/cache_creation_input_tokens"),
                cost_usd: v.get("total_cost_usd").and_then(Value::as_f64),
                model: models
                    .filter(|m| m.len() == 1)
                    .and_then(|m| m.keys().next().cloned()),
            });
        }
        // One `turn.completed` per turn; the cached tokens are inside input_tokens.
        AgentKind::Codex => {
            for ev in json_lines(stdout) {
                if str_at(&ev, "/type") != Some("turn.completed") {
                    continue;
                }
                let Some(u) = ev.get("usage") else { continue };
                let cached =
                    count(u, "/cached_input_tokens") + count(u, "/cache_write_input_tokens");
                add(Usage {
                    input_tokens: count(u, "/input_tokens").saturating_sub(cached),
                    output_tokens: count(u, "/output_tokens"),
                    cached_tokens: cached,
                    cost_usd: None,
                    model: None,
                });
            }
        }
        // One document. Thinking is inside output_tokens, as total_tokens is input + output;
        // the cache reads are taken as inside input_tokens, as Gemini's prompt count has them.
        AgentKind::Agy => {
            let v: Value = serde_json::from_str(stdout.trim()).ok()?;
            let u = v.get("usage")?;
            let cached = count(u, "/cache_read_tokens");
            add(Usage {
                input_tokens: count(u, "/input_tokens").saturating_sub(cached),
                output_tokens: count(u, "/output_tokens"),
                cached_tokens: cached,
                cost_usd: None,
                model: None,
            });
        }
        // `input_tokens` counts what came from the cache too.
        AgentKind::Agentos => {
            let v = json_lines(stdout).filter(|v| str_at(v, "/type") == Some("result")).last()?;
            let u = v.get("usage")?;
            let cached = count(u, "/cached_input_tokens");
            add(Usage {
                input_tokens: count(u, "/input_tokens").saturating_sub(cached),
                output_tokens: count(u, "/output_tokens"),
                cached_tokens: cached,
                cost_usd: None,
                model: None,
            });
        }
        // One `step_finish` per model call, reasoning apart from output.
        AgentKind::Opencode => {
            for ev in json_lines(stdout) {
                if str_at(&ev, "/type") != Some("step_finish") {
                    continue;
                }
                let Some(t) = ev.pointer("/part/tokens") else {
                    continue;
                };
                add(Usage {
                    input_tokens: count(t, "/input"),
                    output_tokens: count(t, "/output") + count(t, "/reasoning"),
                    cached_tokens: count(t, "/cache/read") + count(t, "/cache/write"),
                    cost_usd: ev.pointer("/part/cost").and_then(Value::as_f64),
                    model: None,
                });
            }
        }
        // One assistant `message_end` per model call, which names provider and model.
        AgentKind::Pi => {
            for ev in json_lines(stdout) {
                if str_at(&ev, "/type") != Some("message_end")
                    || str_at(&ev, "/message/role") != Some("assistant")
                {
                    continue;
                }
                let Some(u) = ev.pointer("/message/usage") else {
                    continue;
                };
                let model = match (
                    str_at(&ev, "/message/provider"),
                    str_at(&ev, "/message/model"),
                ) {
                    (Some(p), Some(m)) => Some(format!("{p}/{m}")),
                    (None, Some(m)) => Some(m.to_owned()),
                    _ => None,
                };
                add(Usage {
                    input_tokens: count(u, "/input"),
                    output_tokens: count(u, "/output"),
                    cached_tokens: count(u, "/cacheRead") + count(u, "/cacheWrite"),
                    cost_usd: u.pointer("/cost/total").and_then(Value::as_f64),
                    model,
                });
            }
        }
        _ => {}
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    // spec: agentos.AC-005
    #[test]
    fn parses_real_output_of_every_kind() {
        for kind in AgentKind::ALL {
            let out = parse(kind, &fixture(&format!("{kind}.ok.out")))
                .unwrap_or_else(|e| panic!("{kind}: {e}"));
            assert_eq!(out.text, "pong", "{kind}");
            assert!(out.session.is_some(), "{kind} session id");
        }
    }

    #[test]
    fn reads_the_usage_of_every_kind_as_the_workers_count_it() {
        let u = |input, output, cached, cost: Option<f64>, model: Option<&str>| Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            cost_usd: cost,
            model: model.map(str::to_owned),
        };
        let want = [
            (
                AgentKind::Claude,
                u(2, 4, 49_921, Some(0.00773737), Some("claude-haiku-5-5")),
            ),
            (AgentKind::Codex, u(5_526, 5, 10_752, None, None)),
            (AgentKind::Agy, u(12_334, 24, 0, None, None)),
            (AgentKind::Opencode, u(4, 4, 14_920, Some(0.0), None)),
            (AgentKind::Agentos, u(659, 4, 7558, None, None)),
            (
                AgentKind::Pi,
                u(
                    4,
                    4,
                    13_046,
                    Some(0.0),
                    Some("opencode-go/claude-haiku-5-5"),
                ),
            ),
        ];
        for (kind, want) in want {
            let got = usage(kind, &fixture(&format!("{kind}.ok.out")));
            assert_eq!(got, Some(want), "{kind}");
        }
        // A failed run reports what it used; output with no usage reports none.
        assert_eq!(
            usage(AgentKind::Pi, &fixture("pi.err.out")).map(|u| u.cached_tokens),
            Some(12_882)
        );
        assert_eq!(
            usage(AgentKind::Opencode, &fixture("opencode.err.out")),
            None
        );
        assert_eq!(usage(AgentKind::Claude, "not json"), None);
        // Two turns of one run add up.
        let two = format!(
            "{0}\n{0}",
            r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":4,"output_tokens":1}}"#
        );
        assert_eq!(usage(AgentKind::Codex, &two), Some(u(12, 2, 8, None, None)));
    }

    #[test]
    fn surfaces_cli_errors() {
        let e = parse(AgentKind::Pi, &fixture("pi.err.out")).expect_err("pi error");
        assert!(e.contains("Refresh token expired"), "{e}");
        let e =
            parse(AgentKind::Opencode, &fixture("opencode.err.out")).expect_err("opencode error");
        assert!(e.contains("x-api-key"), "{e}");
        let e = parse(
            AgentKind::Claude,
            r#"{"type":"result","is_error":true,"result":"boom"}"#,
        )
        .expect_err("claude error");
        assert_eq!(e, "claude: boom");
        // spec: agentos.AC-005
        let e = parse(
            AgentKind::Agentos,
            r#"{"type":"result","error":"no model is set","error_kind":"run","usage":{"input_tokens":0,"output_tokens":0}}"#,
        )
        .expect_err("agentos error");
        assert_eq!(e, "agentos: no model is set");
        let e = parse(AgentKind::Agy, r#"{"status":"ERROR","response":"nope"}"#).expect_err("agy");
        assert!(e.contains("ERROR"), "{e}");
        assert!(
            parse(
                AgentKind::Codex,
                r#"{"type":"turn.failed","error":{"message":"quota"}}"#
            )
            .expect_err("codex")
            .contains("quota")
        );
    }

    fn req(kind: AgentKind) -> WakeRequest<'static> {
        WakeRequest {
            kind,
            prompt: "hello",
            resume: None,
            new_session: None,
            model: Some("m1"),
            effort: Some("high"),
            mcp: None,
        }
    }

    #[test]
    fn builds_the_checked_flags() {
        let a = build(&req(AgentKind::Claude)).args;
        assert_eq!(
            a,
            [
                "-p",
                "--output-format",
                "json",
                "--model",
                "m1",
                "--effort",
                "high",
                "--",
                "hello"
            ]
        );

        let mut r = req(AgentKind::Codex);
        r.resume = Some("T1");
        let a = build(&r).args;
        assert_eq!(&a[..3], ["exec", "resume", "T1"]);
        assert!(
            a.contains(&r#"model_reasoning_effort="high""#.to_owned()),
            "{a:?}"
        );
        assert_eq!(a.last().map(String::as_str), Some("hello"));

        let a = build(&req(AgentKind::Agy)).args;
        assert_eq!(&a[..2], ["-p", "hello"]);

        let a = build(&req(AgentKind::Pi)).args;
        assert!(a.windows(2).any(|w| w == ["--model", "m1:high"]), "{a:?}");

        let mut r = req(AgentKind::Pi);
        r.new_session = Some("S9");
        assert!(
            build(&r)
                .args
                .windows(2)
                .any(|w| w == ["--session-id", "S9"])
        );
    }

    #[test]
    fn attaches_mcp_where_the_cli_allows() {
        let env = vec![("FLEETOS_HOME".to_owned(), "/h".to_owned())];
        let exe = Path::new("/bin/fleetos");
        for kind in AgentKind::ALL {
            let mut r = req(kind);
            r.mcp = Some(McpAttach { exe, env: &env });
            let inv = build(&r);
            let all = format!("{:?} {:?}", inv.args, inv.env);
            assert_eq!(
                all.contains("/bin/fleetos"),
                supports_mcp_attach(kind),
                "{kind}: {all}"
            );
            if supports_mcp_attach(kind) {
                assert!(all.contains("FLEETOS_HOME"), "{kind}: {all}");
            }
            match kind {
                AgentKind::Codex => assert!(all.contains("default_tools_approval_mode"), "{all}"),
                AgentKind::Opencode => assert!(inv.args.contains(&"--standalone".to_owned())),
                AgentKind::Pi => assert!(inv.args.windows(2).any(|w| w == ["-e", "builtin:mcp"])),
                AgentKind::Agy => assert!(all.contains("mcp(fleetos/*)"), "{all}"),
                _ => {}
            }
        }
    }
}
