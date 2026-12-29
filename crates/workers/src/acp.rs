//! ACP (Agent Client Protocol) client for `agy acp`, `opencode acp` and `agentos acp`.
//!
//! Checked against both on 2026-11-27: `initialize`, `session/new` (with `mcpServers`),
//! `session/prompt` returning `stopReason`, `session/update` notifications, the
//! `session/request_permission` request, and the `session/cancel` notification.
//! Model: agy takes `session/set_model`; opencode has no such method and takes
//! `session/set_config_option` with `configId: "model"`.
//! Checked on 2026-11-29: agy names the running model in `models.currentModelId` of
//! `session/new` and `session/load`, and answers `session/set_model` with `{}`. opencode has no
//! `models` there; it and its `session/set_config_option` answer carry `configOptions`.
//! Checked on 2026-12-29 with agentos 0.1.43: as opencode, with `configOptions` everywhere. It
//! always asks before changes and commands and has no flag for bypass, so its requests are
//! answered here then.

use std::collections::{HashMap, VecDeque};

use fleetos_proto::AgentKind;
use serde_json::{Value, json};

use crate::{
    Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, compact, count, str_at, text_of,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Init,
    NewSession,
    SetModel,
    Prompt,
    LoadSession,
}

pub struct Acp {
    kind: AgentKind,
    bypass: bool,
    cwd: String,
    model: Option<String>,
    /// The model the agent says it runs.
    running: Option<String>,
    /// The model ids the session offers (agy's `models.availableModels`), when it lists them.
    offered: Option<Vec<String>>,
    resume: Option<String>,
    can_load: bool,
    mcp: Option<crate::Mcp>,
    mcp_off: Vec<String>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    session: Option<String>,
    ready: bool,
    backlog: VecDeque<Command>,
    turn: Turn,
    /// Permission request id (as text) -> (JSON-RPC id, options offered).
    perms: HashMap<String, (Value, Vec<Value>)>,
    /// What the worker is told after a request of this task was denied, if one was.
    denied: Option<String>,
    /// Whether this task's worker was already prompted to go on after a denial.
    followed_up: bool,
    /// Session cost in USD from `usage_update` (cumulative in ACP), and how much of it
    /// earlier turns already took.
    session_cost: Option<f64>,
    billed: f64,
    /// Tool calls announced `pending`, whose input is not whole yet: (call id, name, input).
    calls: Vec<(String, String, String)>,
    /// Narration streamed since the last tool call, reported as one paragraph at the next.
    said: String,
}

impl Acp {
    pub fn new(spec: &Spec) -> Self {
        Acp {
            kind: spec.kind,
            bypass: spec.bypass,
            cwd: spec.cwd.display().to_string(),
            model: spec.model.clone(),
            running: None,
            offered: None,
            resume: spec.resume.clone(),
            can_load: false,
            mcp: spec.mcp.clone(),
            mcp_off: spec.user_mcp.off.clone(),
            next_id: 0,
            pending: HashMap::new(),
            session: None,
            ready: false,
            backlog: VecDeque::new(),
            turn: Turn::default(),
            perms: HashMap::new(),
            denied: None,
            followed_up: false,
            session_cost: None,
            billed: 0.0,
            calls: Vec::new(),
            said: String::new(),
        }
    }

    /// Whether the model is one of the session's options rather than set by `session/set_model`.
    fn by_option(&self) -> bool {
        matches!(self.kind, AgentKind::Opencode | AgentKind::Agentos)
    }

    /// A `tool_call`. opencode announces a call `pending` before its input is whole (a shell
    /// call with only `{"cwd": ...}`) and sends the command in a later `tool_call_update`, so
    /// such a call waits for that update.
    fn tool_call(&mut self, u: &Value, out: &mut Out) {
        self.flush_said(out);
        let name = str_at(u, "/title")
            .or_else(|| str_at(u, "/name"))
            .unwrap_or("tool")
            .to_owned();
        let detail = tool_input(u).unwrap_or_default();
        match str_at(u, "/toolCallId") {
            Some(id) if str_at(u, "/status") == Some("pending") => {
                self.calls.push((id.to_owned(), name, detail));
            }
            _ => out.event(Event::Tool { name, detail }),
        }
    }

    /// Report the narration streamed since the last tool call, if any.
    fn flush_said(&mut self, out: &mut Out) {
        let text = std::mem::take(&mut self.said);
        let text = text.trim();
        if !text.is_empty() {
            out.event(Event::Said {
                text: text.to_owned(),
            });
        }
    }

    /// A `tool_call_update`: the first one with an input, or the one that ends the call,
    /// reports a call that waited.
    fn tool_call_update(&mut self, u: &Value, out: &mut Out) {
        let Some(at) = str_at(u, "/toolCallId")
            .and_then(|id| self.calls.iter().position(|(call, ..)| call == id))
        else {
            return;
        };
        let input = tool_input(u);
        let ended = matches!(str_at(u, "/status"), Some("completed" | "failed"));
        if input.is_some() || ended {
            let (_, name, announced) = self.calls.remove(at);
            out.event(Event::Tool {
                name,
                detail: input.unwrap_or(announced),
            });
        }
    }

    /// Report the calls still waiting, as announced: their turn is over.
    fn flush_calls(&mut self, out: &mut Out) {
        for (_, name, detail) in self.calls.drain(..) {
            out.event(Event::Tool { name, detail });
        }
    }

    fn request(&mut self, method: &str, params: Value, kind: Pending, out: &mut Out) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        out.write(
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params }),
        );
    }

    fn become_ready(&mut self, out: &mut Out) {
        self.ready = true;
        out.event(Event::Ready {
            session: self.session.clone(),
            model: self.running.clone(),
        });
        while let Some(c) = self.backlog.pop_front() {
            self.on_command(c, out);
        }
    }

    fn prompt(&mut self, text: String, out: &mut Out) {
        let sid = self.session.clone().unwrap_or_default();
        self.turn.start();
        self.request(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": text }] }),
            Pending::Prompt,
            out,
        );
    }

    /// The usage in a `session/prompt` response: per turn, thoughts counted apart from output.
    fn turn_usage(&mut self, response: &Value) -> Option<Usage> {
        let u = response.pointer("/result/usage")?;
        let cost_usd = self.session_cost.map(|total| {
            let turn = (total - self.billed).max(0.0);
            self.billed = self.billed.max(total);
            turn
        });
        Some(Usage {
            input_tokens: count(u, "inputTokens"),
            output_tokens: count(u, "outputTokens") + count(u, "thoughtTokens"),
            cached_tokens: count(u, "cachedReadTokens") + count(u, "cachedWriteTokens"),
            cost_usd,
        })
    }

    fn cancel(&mut self, out: &mut Out) {
        if !self.turn.busy {
            return;
        }
        self.turn.cancelling = true;
        let sid = self.session.clone().unwrap_or_default();
        out.write(
            json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid } }),
        );
        // ACP: a cancelled turn's open permission requests are answered `cancelled`.
        for (_, (id, _)) in self.perms.drain() {
            out.write(json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": { "outcome": "cancelled" } } }));
        }
    }

    fn on_response(&mut self, kind: Pending, msg: &Value, out: &mut Out) {
        let error = msg.get("error").filter(|e| !e.is_null()).map(compact);
        match kind {
            Pending::Init => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("initialize failed: {e}"),
                    });
                    return;
                }
                let servers = match &self.mcp {
                    Some(m) => json!([{
                        "name": "fleetos",
                        "command": m.exe.display().to_string(),
                        "args": ["mcp", "--kind", self.kind.as_str()],
                        "env": m.env.iter().map(|(k, v)| json!({ "name": k, "value": v })).collect::<Vec<_>>(),
                    }]),
                    None => json!([]),
                };
                let cwd = self.cwd.clone();
                self.can_load = msg
                    .pointer("/result/agentCapabilities/loadSession")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(session) = self.resume.clone() {
                    if self.can_load {
                        self.request(
                            "session/load",
                            json!({"sessionId": session, "cwd": cwd, "mcpServers": servers}),
                            Pending::LoadSession,
                            out,
                        );
                    } else {
                        out.event(Event::Note {
                            text:
                                "ACP agent does not support loadSession; prior context was not kept"
                                    .into(),
                        });
                        self.request(
                            "session/new",
                            json!({"cwd": cwd, "mcpServers": servers}),
                            Pending::NewSession,
                            out,
                        );
                    }
                } else {
                    self.request(
                        "session/new",
                        json!({"cwd": cwd, "mcpServers": servers}),
                        Pending::NewSession,
                        out,
                    );
                }
            }
            Pending::NewSession => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("session/new failed: {e}"),
                    });
                    return;
                }
                self.session = str_at(msg, "/result/sessionId").map(str::to_owned);
                self.running = session_model(msg);
                self.offered = offered_models(msg);
                let sid = self.session.clone().unwrap_or_default();
                match self.model.clone() {
                    Some(m) if self.by_option() => self.request(
                        "session/set_config_option",
                        json!({ "sessionId": sid, "configId": "model", "value": m }),
                        Pending::SetModel,
                        out,
                    ),
                    Some(m) => self.request(
                        "session/set_model",
                        json!({ "sessionId": sid, "modelId": m }),
                        Pending::SetModel,
                        out,
                    ),
                    None => self.become_ready(out),
                }
            }
            Pending::LoadSession => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("session/load failed: {e}"),
                    });
                    return;
                }
                self.session = self.resume.clone();
                self.running = session_model(msg);
                self.offered = offered_models(msg);
                let sid = self.session.clone().unwrap_or_default();
                if let Some(m) = self.model.clone() {
                    if self.by_option() {
                        self.request(
                            "session/set_config_option",
                            json!({"sessionId": sid, "configId": "model", "value": m}),
                            Pending::SetModel,
                            out,
                        );
                    } else {
                        self.request(
                            "session/set_model",
                            json!({"sessionId": sid, "modelId": m}),
                            Pending::SetModel,
                            out,
                        );
                    }
                } else {
                    self.become_ready(out);
                }
            }
            Pending::SetModel => {
                match error {
                    Some(e) => out.event(Event::Note {
                        text: format!("model not set, using the default: {e}"),
                    }),
                    // agy answers `{}` even for a model it does not have and keeps running its
                    // default, so an empty answer means the model asked for runs only when the
                    // session offered it.
                    None => match (&self.model, &self.offered) {
                        (Some(m), Some(offered)) if !offered.contains(m) => {
                            out.event(Event::Note {
                                text: format!(
                                    "model {m} is not offered by {} (it offers {}); it runs {}",
                                    self.kind.as_str(),
                                    offered.join(", "),
                                    self.running.as_deref().unwrap_or("its default")
                                ),
                            })
                        }
                        _ => self.running = session_model(msg).or_else(|| self.model.clone()),
                    },
                }
                self.become_ready(out);
            }
            Pending::Prompt => {
                self.flush_said(out);
                let text = std::mem::take(&mut self.turn.text);
                let outcome = match (&error, str_at(msg, "/result/stopReason")) {
                    (Some(_), _) => Outcome::Failed,
                    (None, Some("cancelled")) => Outcome::Cancelled,
                    (None, Some("refusal")) => Outcome::Failed,
                    _ => Outcome::Done,
                };
                let text = match error {
                    Some(e) if text.is_empty() => e,
                    _ => text,
                };
                let usage = self.turn_usage(msg);
                self.flush_calls(out);
                // After a denial agy ends the turn at once with no text, and opencode cancels the
                // turn, so the task would end with no report. Once per task the worker is told
                // what was denied and asked to go on without it.
                let stopped_by_denial = (outcome == Outcome::Done && text.trim().is_empty())
                    || (outcome == Outcome::Cancelled && !self.turn.cancelling);
                if stopped_by_denial
                    && !self.followed_up
                    && let Some(why) = self.denied.take()
                {
                    self.followed_up = true;
                    crate::Usage::merge(&mut self.turn.usage, usage);
                    out.event(Event::Note {
                        text: "the turn stopped after a denied request; asked the worker to go \
                               on without it"
                            .into(),
                    });
                    self.prompt(crate::go_on_after_denial(&why), out);
                    return;
                }
                if let Some(next) = self.turn.end(outcome, text, usage, out) {
                    self.prompt(next, out);
                }
            }
        }
    }
}

/// The answer to a permission request: the option for this one call, or the nearest to it.
fn answer(options: &[Value], allow: bool) -> Value {
    let want = if allow { "allow" } else { "reject" };
    let pick = options
        .iter()
        .find(|o| str_at(o, "/kind").is_some_and(|k| k == format!("{want}_once")))
        .or_else(|| options.iter().find(|o| str_at(o, "/kind").is_some_and(|k| k.starts_with(want))));
    match pick.and_then(|o| str_at(o, "/optionId")) {
        Some(option) => json!({ "outcome": { "outcome": "selected", "optionId": option } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

/// The name the policy knows an AgentOS tool by. Its titles hold text the model wrote, so they
/// decide nothing. A tool of an MCP server is `server.tool` there.
fn agentos_tool(name: &str) -> String {
    match name.split_once('.') {
        Some((server, tool)) => format!("mcp__{server}__{tool}"),
        None => name.to_owned(),
    }
}

/// The input of a tool call or of an update to one, shortened for display.
fn tool_input(u: &Value) -> Option<String> {
    u.get("rawInput").or_else(|| u.get("args")).map(compact)
}

/// The model ids a response that describes the session offers, when it lists them.
fn offered_models(response: &Value) -> Option<Vec<String>> {
    let list = response
        .pointer("/result/models/availableModels")?
        .as_array()?;
    Some(
        list.iter()
            .filter_map(|m| str_at(m, "/modelId").map(str::to_owned))
            .collect(),
    )
}

/// The current model in a response that describes the session.
fn session_model(response: &Value) -> Option<String> {
    str_at(response, "/result/models/currentModelId")
        .or_else(|| {
            let options = response.pointer("/result/configOptions")?.as_array()?;
            let model = options.iter().find(|o| str_at(o, "/id") == Some("model"))?;
            str_at(model, "/currentValue")
        })
        .map(str::to_owned)
}

impl Protocol for Acp {
    fn args(&self) -> Vec<String> {
        let mut a = vec!["acp".to_owned()];
        // agy only: opencode has no such flag.
        if self.bypass && self.kind == AgentKind::Agy {
            a.push("--dangerously-skip-permissions".into());
        }
        a
    }

    fn env(&self) -> Vec<(String, String)> {
        // opencode runs every tool unasked unless its config says "ask" (seen with 2.4.3), so
        // outside bypass it is told to ask for shell commands and edits, which then reach the
        // policy and its hold rules like any other agent's requests.
        let ask = self.kind == AgentKind::Opencode && !self.bypass;
        if self.mcp_off.is_empty() && !ask {
            return Vec::new();
        }
        let mut config = serde_json::Map::new();
        if !self.mcp_off.is_empty() {
            // opencode lays this over its configs. It takes only a whole entry, which replaces
            // the real one, so a stand-in that is switched off: nothing of the real one is copied.
            let off = json!({ "type": "local", "command": ["true"], "enabled": false });
            let servers: serde_json::Map<String, Value> = self
                .mcp_off
                .iter()
                .map(|name| (name.clone(), off.clone()))
                .collect();
            config.insert("mcp".into(), Value::Object(servers));
        }
        if ask {
            config.insert("permission".into(), json!({ "bash": "ask", "edit": "ask" }));
        }
        vec![(
            "OPENCODE_CONFIG_CONTENT".to_owned(),
            Value::Object(config).to_string(),
        )]
    }

    fn is_busy(&self) -> bool {
        self.turn.busy
    }

    fn on_start(&mut self, out: &mut Out) {
        self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                // No fs or terminal: the agent uses its own tools, FleetOS only relays.
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                "clientInfo": { "name": "fleetos", "version": env!("CARGO_PKG_VERSION") },
            }),
            Pending::Init,
            out,
        );
    }

    fn on_line(&mut self, msg: Value, out: &mut Out) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned().filter(|i| !i.is_null());
        match (method, id) {
            (None, Some(id)) => {
                if let Some(kind) = id.as_u64().and_then(|n| self.pending.remove(&n)) {
                    self.on_response(kind, &msg, out);
                }
            }
            (Some("session/request_permission"), Some(id)) => {
                let call = msg
                    .pointer("/params/toolCall")
                    .cloned()
                    .unwrap_or(Value::Null);
                let named = str_at(&call, "/name").filter(|_| self.kind == AgentKind::Agentos);
                let tool = match named {
                    Some(name) => agentos_tool(name),
                    None => str_at(&call, "/title")
                        .or_else(|| str_at(&call, "/name"))
                        .or_else(|| str_at(&call, "/kind"))
                        .unwrap_or("tool")
                        .to_owned(),
                };
                let asked = call.get("rawInput").or_else(|| call.get("args"));
                let detail = asked.map(compact).unwrap_or_default();
                let full = asked.map(text_of).unwrap_or_default();
                let options = msg
                    .pointer("/params/options")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if self.bypass && self.kind == AgentKind::Agentos {
                    let result = answer(&options, true);
                    out.write(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                    return;
                }
                let request = format!("acp-{}", compact(&id));
                self.perms.insert(request.clone(), (id, options));
                out.event(Event::ApprovalNeeded {
                    request,
                    tool,
                    detail,
                    full,
                });
            }
            (Some(_), Some(id)) => {
                // fs/*, terminal/*: not offered in clientCapabilities.
                out.write(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "not supported by fleetos" } }));
            }
            // A session that is loaded tells its whole past again before it answers the load.
            (Some("session/update"), None)
                if self.pending.values().any(|p| matches!(p, Pending::LoadSession)) => {}
            (Some("session/update"), None) => {
                let u = msg
                    .pointer("/params/update")
                    .cloned()
                    .unwrap_or(Value::Null);
                match str_at(&u, "/sessionUpdate") {
                    Some("agent_message_chunk") => {
                        if let Some(t) = str_at(&u, "/content/text") {
                            self.turn.text.push_str(t);
                            self.said.push_str(t);
                        }
                    }
                    Some("usage_update") => {
                        if str_at(&u, "/cost/currency") == Some("USD") {
                            self.session_cost = u.pointer("/cost/amount").and_then(Value::as_f64);
                        }
                    }
                    Some("tool_call") => self.tool_call(&u, out),
                    Some("tool_call_update") => self.tool_call_update(&u, out),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn on_command(&mut self, cmd: Command, out: &mut Out) {
        if !self.ready {
            self.backlog.push_back(cmd);
            return;
        }
        match cmd {
            Command::Prompt(t) => {
                self.denied = None;
                self.followed_up = false;
                self.prompt(t, out)
            }
            Command::StopBackground | Command::Defer { .. } => {}
            Command::Cancel => {
                self.turn.after = None;
                self.cancel(out);
            }
            Command::Steer(t) if self.turn.busy => {
                self.turn.after = Some(t);
                self.cancel(out);
            }
            Command::Steer(t) => self.prompt(t, out),
            Command::Answer {
                request,
                allow,
                note,
            } => {
                if !allow {
                    self.denied = Some(note.unwrap_or_else(|| "denied by the supervisor".into()));
                }
                let Some((id, options)) = self.perms.remove(&request) else {
                    out.event(Event::Note {
                        text: format!("no open permission request {request}"),
                    });
                    return;
                };
                let result = answer(&options, allow);
                out.write(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Step, captured, run, spec, usage, usages};

    #[test]
    fn bypass_flag_is_for_agy_only() {
        let bypass = |kind| {
            let s = crate::Spec {
                bypass: true,
                ..spec(kind)
            };
            Acp::new(&s).args()
        };
        assert_eq!(
            bypass(AgentKind::Agy),
            ["acp", "--dangerously-skip-permissions"]
        );
        assert_eq!(bypass(AgentKind::Opencode), ["acp"]);
        assert_eq!(Acp::new(&spec(AgentKind::Agy)).args(), ["acp"]);
    }

    fn handshake(kind: AgentKind) -> Vec<Step> {
        vec![
            Step::Line(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "S1" } })),
            Step::Line(
                json!({ "jsonrpc": "2.0", "id": 3, "result": if kind != AgentKind::Agy { json!({ "configOptions": [] }) } else { json!(null) } }),
            ),
        ]
    }

    // spec: agentos.AC-001
    #[test]
    fn sets_the_model_the_way_each_agent_accepts() {
        for (kind, method) in [
            (AgentKind::Agy, "session/set_model"),
            (AgentKind::Opencode, "session/set_config_option"),
            (AgentKind::Agentos, "session/set_config_option"),
        ] {
            let mut p = Acp::new(&spec(kind));
            let (writes, events) = run(&mut p, handshake(kind));
            assert_eq!(writes[2]["method"], json!(method), "{kind}");
            assert_eq!(
                events,
                vec![Event::Ready {
                    session: Some("S1".into()),
                    // Neither handshake answer names a model, so the one just set runs.
                    model: Some("m1".into()),
                }]
            );
        }
    }

    /// What a worker of AgentOS does with a request for the shell, in the shape of a real one.
    fn agentos_asks(bypass: bool) -> (Vec<Value>, Vec<Event>) {
        let mut p = Acp::new(&crate::Spec { bypass, ..spec(AgentKind::Agentos) });
        let mut steps = handshake(AgentKind::Agentos);
        steps.push(Step::Line(json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": { "sessionId": "S1",
            "toolCall": { "toolCallId": "c1", "name": "shell", "title": "Read notes.md", "kind": "execute", "status": "pending", "rawInput": { "command": "git push" } },
            "options": [ { "optionId": "always", "name": "Always", "kind": "allow_always" }, { "optionId": "allow", "name": "Allow", "kind": "allow_once" }, { "optionId": "reject", "name": "Reject", "kind": "reject_once" } ] } })));
        run(&mut p, steps)
    }

    // spec: agentos.AC-006
    #[test]
    fn a_loaded_session_does_not_report_its_past_as_new() {
        let mut p = Acp::new(&crate::Spec { resume: Some("S1".into()), ..spec(AgentKind::Agentos) });
        let update = |u: Value| Step::Line(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "S1", "update": u } }));
        let (_, events) = run(&mut p, vec![
            Step::Line(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1, "agentCapabilities": { "loadSession": true } } })),
            update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "name": "shell", "status": "completed", "rawInput": { "command": "git push" } })),
            update(json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Pushed." } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 2, "result": { "configOptions": [] } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 3, "result": { "configOptions": [] } })),
        ]);
        assert_eq!(events, vec![Event::Ready { session: Some("S1".into()), model: Some("m1".into()) }]);
    }

    // spec: agentos.AC-003
    #[test]
    fn an_agentos_request_is_known_by_its_tool_and_not_its_title() {
        let (_, events) = agentos_asks(false);
        let full = r#"{"command":"git push"}"#.to_owned();
        assert!(events.contains(&Event::ApprovalNeeded {
            request: "acp-7".into(),
            tool: "shell".into(),
            detail: full.clone(),
            full,
        }), "{events:?}");
        assert_eq!(agentos_tool("fleetos.fleetos_ask"), "mcp__fleetos__fleetos_ask");
    }

    // spec: agentos.AC-004
    #[test]
    fn agentos_with_bypass_is_allowed_one_call_at_a_time() {
        let (writes, events) = agentos_asks(true);
        assert!(writes.contains(&json!({ "jsonrpc": "2.0", "id": 7, "result": { "outcome": { "outcome": "selected", "optionId": "allow" } } })), "{writes:?}");
        assert!(!events.iter().any(|e| matches!(e, Event::ApprovalNeeded { .. })), "{events:?}");
    }

    /// The model of the `Ready` after `initialize`, a captured `session/new` response and, when
    /// a model was asked for, the answer to setting it.
    fn ready_model(kind: AgentKind, asked: Option<&str>, lines: Vec<Value>) -> Option<String> {
        let mut s = spec(kind);
        s.model = asked.map(str::to_owned);
        let mut steps = vec![Step::Line(
            json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } }),
        )];
        steps.extend(lines.into_iter().map(Step::Line));
        run(&mut Acp::new(&s), steps)
            .1
            .into_iter()
            .find_map(|e| match e {
                Event::Ready { model, .. } => Some(model),
                _ => None,
            })
            .expect("ready")
    }

    #[test]
    fn the_model_comes_from_captured_agy_session_lines() {
        let new = captured(include_str!("../tests/fixtures/agy-model.jsonl")).remove(0);
        assert_eq!(
            ready_model(AgentKind::Agy, None, vec![new.clone()]).as_deref(),
            Some("gemini-4-neon-high")
        );
        let set = json!({ "jsonrpc": "2.0", "result": {}, "id": 3 });
        // An offered model, answered `{}`: it runs.
        assert_eq!(
            ready_model(
                AgentKind::Agy,
                Some("gemini-4-neon-xhigh"),
                vec![new.clone(), set.clone()]
            )
            .as_deref(),
            Some("gemini-4-neon-xhigh")
        );
        // A model the session does not offer is answered `{}` as well, but agy keeps its
        // default (seen live on 2026-12-01 with gemini-3.8-flash-low): that is what runs.
        assert_eq!(
            ready_model(AgentKind::Agy, Some("gemini-3.8-flash-low"), vec![new, set]).as_deref(),
            Some("gemini-4-neon-high")
        );
    }

    #[test]
    fn a_model_agy_does_not_offer_is_reported_in_a_note() {
        let new = captured(include_str!("../tests/fixtures/agy-model.jsonl")).remove(0);
        let mut s = spec(AgentKind::Agy);
        s.model = Some("gemini-3.8-flash-low".into());
        let steps = vec![
            Step::Line(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } })),
            Step::Line(new),
            Step::Line(json!({ "jsonrpc": "2.0", "result": {}, "id": 3 })),
        ];
        let events = run(&mut Acp::new(&s), steps).1;
        assert!(
            events.iter().any(|e| matches!(e, Event::Note { text }
                if text.contains("gemini-3.8-flash-low is not offered")
                    && text.contains("runs gemini-4-neon-high"))),
            "{events:?}"
        );
    }

    #[test]
    fn the_model_comes_from_captured_opencode_session_lines() {
        // session/new, an accepted set_config_option and a rejected one.
        let lines = captured(include_str!("../tests/fixtures/opencode-model.jsonl"));
        let [new, accepted, rejected] = &lines[..] else {
            panic!("three lines");
        };
        let of = |asked, set: Option<&Value>| {
            let lines = std::iter::once(new).chain(set).cloned().collect();
            ready_model(AgentKind::Opencode, asked, lines)
        };
        assert_eq!(of(None, None).as_deref(), Some("opencode/flint-40b-free"));
        assert_eq!(
            of(Some("anthropic/claude-haiku-5-5"), Some(accepted)).as_deref(),
            Some("anthropic/claude-haiku-5-5")
        );
        // The agent keeps its own model, so that is what runs.
        assert_eq!(
            of(Some("claude-agent/haiku"), Some(rejected)).as_deref(),
            Some("opencode/flint-40b-free")
        );
    }

    /// A denial, then the turn's end as `kind` sends it: agy ends with no text, opencode cancels.
    fn after_denial(kind: AgentKind, stop: &str) -> (Vec<Value>, Vec<Event>) {
        let mut p = Acp::new(&spec(kind));
        let mut steps = handshake(kind);
        steps.extend([
            Step::Cmd(Command::Prompt("push it".into())),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": { "sessionId": "S1",
                "toolCall": { "toolCallId": "c1", "title": "git push origin HEAD", "rawInput": { "command": "git push origin HEAD" } },
                "options": [ { "optionId": "allow", "kind": "allow_once" }, { "optionId": "deny", "kind": "reject_once" } ] } })),
            Step::Cmd(Command::Answer { request: "acp-7".into(), allow: false, note: Some("held: cmd:git push *".into()) }),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 4, "result": { "stopReason": stop } })),
        ]);
        run(&mut p, steps)
    }

    #[test]
    fn a_turn_stopped_by_a_denial_is_prompted_to_go_on_once() {
        for (kind, stop) in [
            (AgentKind::Agy, "end_turn"),
            (AgentKind::Opencode, "cancelled"),
        ] {
            let (writes, events) = after_denial(kind, stop);
            let follow = writes
                .iter()
                .find(|w| w["method"] == "session/prompt" && w["id"] == 5)
                .unwrap_or_else(|| panic!("{kind:?}: no follow-up prompt in {writes:?}"));
            let text = follow["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap_or_default();
            assert!(
                text.contains("held: cmd:git push *") && text.contains("do those now"),
                "{text}"
            );
            assert!(
                !events.iter().any(|e| matches!(e, Event::TurnEnded { .. })),
                "{kind:?}: the task must not end yet: {events:?}"
            );
        }
    }

    #[test]
    fn opencode_is_told_to_ask_unless_bypassed() {
        let env = |bypass| {
            let s = crate::Spec {
                bypass,
                ..spec(AgentKind::Opencode)
            };
            Acp::new(&s).env()
        };
        let asked = env(false);
        let config: Value = serde_json::from_str(&asked[0].1).expect("json");
        assert_eq!(asked[0].0, "OPENCODE_CONFIG_CONTENT");
        assert_eq!(
            config["permission"],
            json!({ "bash": "ask", "edit": "ask" })
        );
        assert!(env(true).is_empty());
        assert!(Acp::new(&spec(AgentKind::Agy)).env().is_empty());
    }

    #[test]
    fn prompt_permission_and_cancel() {
        let mut p = Acp::new(&spec(AgentKind::Agy));
        let mut steps = handshake(AgentKind::Agy);
        steps.extend([
            Step::Cmd(Command::Prompt("touch x".into())),
            // Shapes from a real `agy acp` run.
            Step::Line(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "S1",
                "update": { "sessionUpdate": "tool_call", "toolCallId": "c1", "name": "run_command", "args": { "CommandLine": "touch x" } } } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": { "sessionId": "S1",
                "toolCall": { "toolCallId": "c1", "name": "run_command", "args": { "CommandLine": "touch x" } },
                "options": [ { "optionId": "allow", "name": "Allow", "kind": "allow_once" }, { "optionId": "deny", "name": "Deny", "kind": "reject_once" } ] } })),
            Step::Cmd(Command::Answer { request: "acp-7".into(), allow: true, note: None }),
            Step::Line(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "S1",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "done" } } } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 4, "result": { "stopReason": "end_turn" } })),
            Step::Cmd(Command::Prompt("count".into())),
            Step::Cmd(Command::Cancel),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 5, "result": { "stopReason": "cancelled" } })),
        ]);
        let (writes, events) = run(&mut p, steps);
        assert!(writes.contains(&json!({ "jsonrpc": "2.0", "id": 7, "result": { "outcome": { "outcome": "selected", "optionId": "allow" } } })));
        assert!(writes.iter().any(|w| w["method"] == "session/cancel"));
        assert!(events.contains(&Event::ApprovalNeeded {
            request: "acp-7".into(),
            tool: "run_command".into(),
            detail: r#"{"CommandLine":"touch x"}"#.into(),
            full: r#"{"CommandLine":"touch x"}"#.into(),
        }));
        let ends: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, Event::TurnEnded { .. }))
            .collect();
        assert_eq!(
            ends,
            vec![
                &Event::TurnEnded {
                    outcome: Outcome::Done,
                    text: "done".into(),
                    usage: None,
                },
                &Event::TurnEnded {
                    outcome: Outcome::Cancelled,
                    text: String::new(),
                    usage: None,
                },
            ]
        );
    }

    fn tools(events: &[Event]) -> Vec<(&str, &str)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Tool { name, detail } => Some((name.as_str(), detail.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Lines of a real `opencode acp` shell call (2026-11-30): the `tool_call` has only the
    /// cwd, two `tool_call_update`s carry the command, and one ends the call.
    #[test]
    fn an_opencode_shell_call_is_recorded_with_its_command() {
        let mut p = Acp::new(&spec(AgentKind::Opencode));
        let mut steps = handshake(AgentKind::Opencode);
        steps.push(Step::Cmd(Command::Prompt("run it".into())));
        let lines = captured(include_str!("../tests/fixtures/opencode-shell.jsonl"));
        assert_eq!(lines.len(), 4);
        steps.extend(lines.into_iter().map(Step::Line));
        let (_, events) = run(&mut p, steps);
        assert_eq!(
            tools(&events),
            [(
                "shell",
                r#"{"command":"echo hello-fleetos > out.txt","cwd":"/tmp/fleetos-w1/oc/ocproj"}"#
            )]
        );
    }

    #[test]
    fn a_pending_call_that_never_gets_its_input_is_still_recorded() {
        let update = |update: Value| {
            Step::Line(json!({ "jsonrpc": "2.0", "method": "session/update",
                "params": { "sessionId": "S1", "update": update } }))
        };
        let pending = |id: &str| {
            update(
                json!({ "sessionUpdate": "tool_call", "toolCallId": id, "title": "shell",
                "status": "pending", "rawInput": { "cwd": "/w" } }),
            )
        };
        let mut p = Acp::new(&spec(AgentKind::Opencode));
        let mut steps = handshake(AgentKind::Opencode);
        steps.extend([
            Step::Cmd(Command::Prompt("run".into())),
            // Ended without ever sending an input.
            pending("c1"),
            update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "failed" })),
            // Still waiting when the turn ends.
            pending("c2"),
            // An update for a call that was never announced is nothing to record.
            update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c9",
                "status": "in_progress", "rawInput": { "command": "ls" } })),
            Step::Line(json!({ "jsonrpc": "2.0", "id": 4, "result": { "stopReason": "end_turn" } })),
        ]);
        let (_, events) = run(&mut p, steps);
        let cwd = r#"{"cwd":"/w"}"#;
        assert_eq!(tools(&events), [("shell", cwd), ("shell", cwd)]);
        // The call is recorded before the turn's end.
        assert!(matches!(events.last(), Some(Event::TurnEnded { .. })));
    }

    #[test]
    fn commands_before_ready_wait_for_the_session() {
        let mut p = Acp::new(&spec(AgentKind::Agy));
        let mut steps = vec![Step::Cmd(Command::Prompt("early".into()))];
        steps.extend(handshake(AgentKind::Agy));
        let (writes, _) = run(&mut p, steps);
        assert_eq!(
            writes.last().map(|w| w["method"].clone()),
            Some(json!("session/prompt"))
        );
    }

    #[test]
    fn passes_fleetos_as_a_session_mcp_server() {
        let mut s = spec(AgentKind::Opencode);
        s.mcp = Some(crate::Mcp {
            exe: "/bin/fleetos".into(),
            env: vec![("FLEETOS_HOME".into(), "/h".into())],
        });
        let mut p = Acp::new(&s);
        let (writes, _) = run(
            &mut p,
            vec![Step::Line(
                json!({ "jsonrpc": "2.0", "id": 1, "result": {} }),
            )],
        );
        let servers = &writes[1]["params"]["mcpServers"][0];
        assert_eq!(servers["command"], json!("/bin/fleetos"));
        assert_eq!(servers["args"], json!(["mcp", "--kind", "opencode"]));
        assert_eq!(
            servers["env"],
            json!([{ "name": "FLEETOS_HOME", "value": "/h" }])
        );
    }

    fn two_captured_turns(kind: AgentKind, jsonl: &str) -> Vec<Option<Usage>> {
        let mut p = Acp::new(&spec(kind));
        let mut steps = handshake(kind);
        for line in captured(jsonl) {
            // The captured responses answer requests 4 and 5, the first two prompts.
            if line.get("id").is_some() {
                steps.push(Step::Line(line));
                steps.push(Step::Cmd(Command::Prompt("next".into())));
            } else {
                steps.push(Step::Line(line));
            }
        }
        steps.insert(3, Step::Cmd(Command::Prompt("first".into())));
        usages(&run(&mut p, steps).1)
    }

    #[test]
    fn usage_from_captured_agy_responses() {
        assert_eq!(
            two_captured_turns(
                AgentKind::Agy,
                include_str!("../tests/fixtures/agy-usage.jsonl")
            ),
            [
                Some(usage(14_015, 37, 9_814, None)),
                Some(usage(2_107, 1, 9_931, None)),
            ]
        );
    }

    #[test]
    fn usage_from_captured_opencode_responses_with_thoughts_and_cost() {
        assert_eq!(
            two_captured_turns(
                AgentKind::Opencode,
                include_str!("../tests/fixtures/opencode-usage.jsonl")
            ),
            [
                Some(usage(4, 61 + 109, 36_633, Some(0.0))),
                Some(usage(4, 5, 20_367, Some(0.0))),
            ]
        );
    }

    #[test]
    fn resumes_when_supported_and_notes_context_loss_when_not() {
        for (capabilities, expected) in [
            (json!({"loadSession": true}), "session/load"),
            (json!({}), "session/new"),
        ] {
            let mut s = spec(AgentKind::Agy);
            s.resume = Some("S-old".into());
            let mut p = Acp::new(&s);
            let (writes, events) = run(
                &mut p,
                vec![Step::Line(
                    json!({"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":capabilities}}),
                )],
            );
            assert_eq!(writes[1]["method"], json!(expected));
            if expected == "session/new" {
                assert!(events.iter().any(
                    |e| matches!(e, Event::Note { text } if text.contains("context was not kept"))
                ));
            }
        }
    }
}
