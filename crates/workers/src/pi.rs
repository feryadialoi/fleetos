//! Pi as a persistent worker: `pi --mode rpc` (JSONL commands, responses and events).
//!
//! From pi's own docs/rpc.md, rpc-commands.md and json.md (2026-11-27): `prompt`, `steer` and
//! `abort` commands; a run is over at `agent_settled` (with `aborted`); `message_end` carries the
//! assistant message and `stopReason`; `tool_execution_start` names the tool. Pi does not ask
//! before tool calls (docs/security.md), so a pi worker never needs approvals. Extension dialogs
//! (`extension_ui_request`) are dismissed: nobody is at a terminal.

use serde_json::{Value, json};

use crate::{Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, count, result, str_at};

/// Pi puts the usage of one model call on each assistant `message_end`.
fn call_usage(u: &Value) -> Usage {
    Usage {
        input_tokens: count(u, "input"),
        output_tokens: count(u, "output"),
        cached_tokens: count(u, "cacheRead") + count(u, "cacheWrite"),
        cost_usd: u.pointer("/cost/total").and_then(Value::as_f64),
    }
}

pub struct Pi {
    model: Option<String>,
    effort: Option<String>,
    mcp: bool,
    mcp_off: Vec<String>,
    agent_dir: Option<std::path::PathBuf>,
    turn: Turn,
    next: u64,
    error: Option<String>,
    resume: Option<String>,
    session: Option<String>,
}

impl Pi {
    pub fn new(spec: &Spec) -> Self {
        Pi {
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            mcp: spec.mcp.is_some(),
            mcp_off: spec.user_mcp.off.clone(),
            agent_dir: spec.user_mcp.agent_dir.clone(),
            turn: Turn::default(),
            next: 0,
            error: None,
            resume: spec.resume.clone(),
            session: None,
        }
    }

    fn send(&mut self, mut v: Value, out: &mut Out) {
        self.next += 1;
        v["id"] = json!(format!("fleetos-{}", self.next));
        out.write(v);
    }

    fn prompt(&mut self, text: String, out: &mut Out) {
        self.turn.start();
        self.error = None;
        self.send(json!({ "type": "prompt", "message": text }), out);
    }
}

impl Protocol for Pi {
    fn is_busy(&self) -> bool {
        self.turn.busy
    }

    fn args(&self) -> Vec<String> {
        let mut a = vec!["--mode".to_owned(), "rpc".to_owned()];
        if let Some(s) = &self.resume {
            a.extend(["--session-id".into(), s.clone()]);
        }
        if let Some(m) = &self.model {
            let m = match &self.effort {
                Some(e) if !m.contains(':') => format!("{m}:{e}"),
                _ => m.clone(),
            };
            a.extend(["--model".to_owned(), m]);
        }
        if self.mcp {
            // fleetos comes from ~/.pi/agent/mcp.json; pi settings may switch MCP off.
            a.extend(["-e".to_owned(), "builtin:mcp".to_owned()]);
        }
        if !self.mcp_off.is_empty() {
            // pi has no way to leave a server out of one run, only its tools: it still
            // connects. A tool's name has `_` for whatever else is in its server's.
            let tools: Vec<String> = self
                .mcp_off
                .iter()
                .map(|name| {
                    let name = name.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
                    format!("mcp__{name}__*")
                })
                .collect();
            a.extend(["--exclude-tools".to_owned(), tools.join(",")]);
        }
        a
    }

    fn env(&self) -> Vec<(String, String)> {
        let dir = self.agent_dir.as_ref().map(|d| d.display().to_string());
        dir.map(|d| ("PI_CODING_AGENT_DIR".to_owned(), d)).into_iter().collect()
    }

    fn on_start(&mut self, out: &mut Out) {
        self.send(json!({"type":"get_state"}), out);
    }

    fn on_line(&mut self, msg: Value, out: &mut Out) {
        match str_at(&msg, "/type") {
            Some("response") if str_at(&msg, "/command") == Some("get_state") => {
                self.session = str_at(&msg, "/data/sessionId").map(str::to_owned);
                // Written `provider/id`, which is also how `--model` takes it.
                let model = str_at(&msg, "/data/model/id").map(|id| {
                    match str_at(&msg, "/data/model/provider") {
                        Some(provider) => format!("{provider}/{id}"),
                        None => id.to_owned(),
                    }
                });
                out.event(Event::Ready {
                    session: self.session.clone(),
                    model,
                });
            }
            Some("response") => {
                if msg.get("success") == Some(&json!(false))
                    && str_at(&msg, "/command") == Some("prompt")
                {
                    let e = str_at(&msg, "/error")
                        .unwrap_or("prompt rejected")
                        .to_owned();
                    if let Some(next) = self.turn.end(Outcome::Failed, e, None, out) {
                        self.prompt(next, out);
                    }
                }
            }
            Some("message_end") if str_at(&msg, "/message/role") == Some("assistant") => {
                let m = msg.get("message").cloned().unwrap_or(Value::Null);
                if self.turn.busy {
                    Usage::merge(&mut self.turn.usage, m.get("usage").map(call_usage));
                }
                if str_at(&m, "/stopReason") == Some("error") {
                    self.error = Some(str_at(&m, "/errorMessage").unwrap_or("error").to_owned());
                }
                let text: String = m
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|bs| {
                        bs.iter()
                            .filter(|b| str_at(b, "/type") == Some("text"))
                            .filter_map(|b| str_at(b, "/text"))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    out.event(Event::Said { text: text.trim().to_owned(), before: None });
                }
                if !text.is_empty() {
                    self.turn.text = text;
                }
            }
            Some("tool_execution_start") => out.event(Event::tool(
                str_at(&msg, "/toolCallId").unwrap_or_default(),
                str_at(&msg, "/toolName").unwrap_or("tool"),
                msg.get("args"),
            )),
            Some("tool_execution_end") => {
                let of = |p: &str| str_at(&msg, p);
                // An edit says its change as a patch; the path is in its header.
                let diff = of("/result/details/patch").map(|p| {
                    let path = p.lines().find_map(|l| l.strip_prefix("+++ ")).unwrap_or("").trim();
                    result::patch(path, p)
                });
                let failed = msg.get("isError").and_then(Value::as_bool);
                let text = msg.pointer("/result/content").map(result::blocks).unwrap_or_default();
                let call = of("/toolCallId").unwrap_or_default();
                out.event(Event::tool_end(call, failed.map(|f| !f), &text, diff.into_iter().collect()));
            }
            Some("agent_settled") if self.turn.busy => {
                let aborted = msg.get("aborted").and_then(Value::as_bool).unwrap_or(false);
                let (outcome, text) = match (aborted, self.error.take()) {
                    (true, _) => (Outcome::Cancelled, std::mem::take(&mut self.turn.text)),
                    (false, Some(e)) => (Outcome::Failed, e),
                    (false, None) => (Outcome::Done, std::mem::take(&mut self.turn.text)),
                };
                if let Some(next) = self.turn.end(outcome, text, None, out) {
                    self.prompt(next, out);
                }
            }
            Some("extension_ui_request") => {
                if let (Some(id), Some("select" | "confirm" | "input" | "editor")) =
                    (msg.get("id").cloned(), str_at(&msg, "/method"))
                {
                    out.write(
                        json!({ "type": "extension_ui_response", "id": id, "cancelled": true }),
                    );
                }
            }
            _ => {}
        }
    }

    fn on_command(&mut self, cmd: Command, out: &mut Out) {
        match cmd {
            Command::Prompt(t) => self.prompt(t, out),
            Command::StopBackground | Command::Defer { .. } => {}
            Command::Cancel if self.turn.busy => {
                self.turn.after = None;
                self.turn.cancelling = true;
                self.send(json!({ "type": "abort" }), out);
            }
            Command::Cancel => {
                self.turn.after = None;
            }
            Command::Steer(t) if self.turn.busy => {
                self.send(json!({ "type": "steer", "message": t }), out);
                out.event(Event::Note {
                    text: "steered the running turn".into(),
                });
            }
            Command::Steer(t) => self.prompt(t, out),
            Command::Answer { request, .. } => out.event(Event::Note {
                text: format!("pi does not ask for approvals ({request})"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Step, captured, run, spec, usage, usages};
    use fleetos_proto::AgentKind;

    #[test]
    fn prompt_steer_abort() {
        let mut p = Pi::new(&spec(AgentKind::Pi));
        let (writes, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("hi".into())),
                Step::Line(
                    json!({ "type": "tool_execution_start", "toolCallId": "c", "toolName": "bash", "args": { "command": "ls" } }),
                ),
                Step::Line(
                    json!({ "type": "message_end", "message": { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "pong" }] } }),
                ),
                Step::Line(json!({ "type": "agent_settled", "aborted": false })),
                Step::Cmd(Command::Prompt("count".into())),
                Step::Cmd(Command::Steer("stop".into())),
                Step::Cmd(Command::Cancel),
                Step::Line(json!({ "type": "agent_settled", "aborted": true })),
            ],
        );
        let types: Vec<_> = writes
            .iter()
            .map(|w| w["type"].as_str().unwrap_or("").to_owned())
            .collect();
        assert_eq!(types, ["get_state", "prompt", "prompt", "steer", "abort"]);
        let ends: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { outcome, text, .. } => Some((*outcome, text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![
                (Outcome::Done, "pong".into()),
                (Outcome::Cancelled, String::new())
            ]
        );
        assert!(events.contains(&Event::Tool {
            call: "c".into(),
            name: "bash".into(),
            detail: r#"{"command":"ls"}"#.into(),
            full: None,
        }));
    }

    #[test]
    fn a_model_error_fails_the_turn() {
        let mut p = Pi::new(&spec(AgentKind::Pi));
        let (_, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("hi".into())),
                Step::Line(
                    json!({ "type": "message_end", "message": { "role": "assistant", "stopReason": "error", "errorMessage": "Refresh token expired", "content": [] } }),
                ),
                Step::Line(json!({ "type": "agent_settled", "aborted": false })),
            ],
        );
        assert!(events.contains(&Event::TurnEnded {
            outcome: Outcome::Failed,
            text: "Refresh token expired".into(),
            usage: None,
        }));
    }

    #[test]
    fn the_model_comes_from_the_captured_get_state_response() {
        let mut p = Pi::new(&spec(AgentKind::Pi));
        let line = captured(include_str!("../tests/fixtures/pi-model.jsonl")).remove(0);
        let (_, events) = run(&mut p, vec![Step::Line(line)]);
        assert_eq!(
            events,
            [Event::Ready {
                session: Some("01a225b4-0523-72ff-b81f-5c52a95c831f".into()),
                model: Some("opencode-go/claude-haiku-5-5".into()),
            }]
        );
    }

    #[test]
    fn usage_from_captured_message_end_lines_is_summed_per_turn() {
        let mut p = Pi::new(&spec(AgentKind::Pi));
        let lines = captured(include_str!("../tests/fixtures/pi-usage.jsonl"));
        let settled = || Step::Line(json!({ "type": "agent_settled", "aborted": false }));
        // The first turn made two model calls: the tool call, then the answer.
        let got = usages(
            &run(
                &mut p,
                vec![
                    Step::Cmd(Command::Prompt("one".into())),
                    Step::Line(lines[0].clone()),
                    Step::Line(lines[1].clone()),
                    settled(),
                    Step::Cmd(Command::Prompt("two".into())),
                    Step::Line(lines[2].clone()),
                    settled(),
                ],
            )
            .1,
        );
        assert_eq!(
            got,
            [
                Some(usage(6, 53, 26_201, Some(0.0))),
                Some(usage(4, 5, 13_147, Some(0.0))),
            ]
        );
    }
}
