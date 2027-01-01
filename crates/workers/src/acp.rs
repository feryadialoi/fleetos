//! ACP (Agent Client Protocol) client, for every agent that speaks it. Where agents differ is in
//! their definitions (`fleetos_proto::agent::Acp`), with what was seen of each; none is named here.
//!
//! Used: `initialize`, `session/new` and `session/load` (with `mcpServers`), `session/prompt`
//! returning `stopReason`, `session/update` notifications, the `session/request_permission`
//! request, and the `session/cancel` notification.
//! A model is set by `session/set_model`, where the session names the running one in
//! `models.currentModelId`, or by `session/set_config_option` with `configId: "model"`, where the
//! session and the answer carry `configOptions`.

use std::collections::{HashMap, HashSet, VecDeque};

use fleetos_proto::AgentKind;
use fleetos_proto::agent::{self, SetModel, ToolName};
use serde_json::{Value, json};

use crate::{
    Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, compact, count, result, str_at, text_of,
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
    /// How this agent speaks the protocol.
    how: &'static agent::Acp,
    bypass: bool,
    cwd: String,
    model: Option<String>,
    /// The model the agent says it runs.
    running: Option<String>,
    /// The model ids the session offers (`models.availableModels`), when it lists them.
    offered: Option<Vec<String>>,
    resume: Option<String>,
    can_load: bool,
    mcp: Option<crate::Mcp>,
    mcp_off: Vec<String>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    session: Option<String>,
    /// Why it will never have a session.
    refused: Option<String>,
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
    calls: Vec<(String, String, Option<Value>)>,
    /// The calls announced in this turn, by id. One an agent asked about first may only be told of
    /// when it has ended.
    seen: HashSet<String>,
    /// Those of them that ended.
    ended: HashSet<String>,
    /// Narration streamed since the last tool call, reported as one paragraph at the next.
    said: String,
}

impl Acp {
    pub fn new(spec: &Spec) -> Self {
        Acp {
            kind: spec.kind,
            how: &spec.kind.agent().acp,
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
            refused: None,
            ready: false,
            backlog: VecDeque::new(),
            turn: Turn::default(),
            perms: HashMap::new(),
            denied: None,
            followed_up: false,
            session_cost: None,
            billed: 0.0,
            calls: Vec::new(),
            seen: HashSet::new(),
            ended: HashSet::new(),
            said: String::new(),
        }
    }

    /// Take what the answer that opened the session says of its model, and ask for the wanted one.
    fn opened(&mut self, msg: &Value, out: &mut Out) {
        self.running = session_model(msg);
        self.offered = offered_models(msg);
        let sid = self.session.clone().unwrap_or_default();
        let Some(m) = self.model.clone() else {
            return self.become_ready(out);
        };
        let by_option = match self.how.set_model {
            SetModel::Option => true,
            SetModel::Method => false,
            SetModel::Asked if self.offered.is_some() => false,
            SetModel::Asked if model_option(msg).is_some() => true,
            SetModel::Asked => {
                let text = format!("model {m} not set: {} lets nobody choose its model here; it runs its default", self.kind);
                out.event(Event::Note { text });
                return self.become_ready(out);
            }
        };
        let (method, params) = if by_option {
            ("session/set_config_option", json!({ "sessionId": sid, "configId": "model", "value": m }))
        } else {
            ("session/set_model", json!({ "sessionId": sid, "modelId": m }))
        };
        self.request(method, params, Pending::SetModel, out);
    }

    /// The tool of a call, for the policy to judge. A title is mostly text the model wrote, so it
    /// names a tool only for an agent known to fill it itself.
    fn tool_of(&self, call: &Value) -> String {
        let kind = || str_at(call, "/kind").unwrap_or("other").to_owned();
        match self.how.tool {
            ToolName::Kind => kind(),
            ToolName::Name => str_at(call, "/name").map_or_else(kind, tool_named),
            ToolName::Title => str_at(call, "/title")
                .or_else(|| str_at(call, "/name"))
                .or_else(|| str_at(call, "/kind"))
                .unwrap_or("tool")
                .to_owned(),
        }
    }

    /// What a call works on: its input, or without one the files it names, and its title as words
    /// of the agent.
    fn input_of(&self, call: &Value) -> Option<Value> {
        if let Some(input) = raw_input(call) {
            return Some(input.clone());
        }
        if self.how.tool != ToolName::Kind {
            return None;
        }
        let paths = |list: &str| -> Vec<&str> {
            let list = call.pointer(list).and_then(Value::as_array);
            list.into_iter().flatten().filter_map(|l| str_at(l, "/path")).collect()
        };
        let mut files = paths("/locations");
        for p in paths("/content") {
            if !files.contains(&p) {
                files.push(p);
            }
        }
        let mut said = serde_json::Map::new();
        match files[..] {
            [] => {}
            [one] => drop(said.insert("path".into(), json!(one))),
            _ => drop(said.insert("files".into(), files.iter().map(|p| json!({ "path": p })).collect())),
        }
        if let Some(title) = str_at(call, "/title") {
            said.insert("title".into(), json!(title));
        }
        (!said.is_empty()).then_some(Value::Object(said))
    }

    /// A `tool_call`. An agent may announce a call `pending` before its input is whole (a shell
    /// call with only `{"cwd": ...}`) and send the command in a later `tool_call_update`, so
    /// such a call waits for that update.
    fn tool_call(&mut self, u: &Value, out: &mut Out) {
        self.flush_said(out);
        let name = self.shown(u);
        let input = self.input_of(u);
        let id = str_at(u, "/toolCallId");
        self.seen.insert(id.unwrap_or_default().to_owned());
        match id {
            Some(id) if str_at(u, "/status") == Some("pending") => {
                self.calls.push((id.to_owned(), name, input));
            }
            _ => out.event(Event::tool(id.unwrap_or_default(), name, input.as_ref())),
        }
    }

    /// The name of a call in the feed, where nothing is decided by it.
    fn shown(&self, call: &Value) -> String {
        if self.how.tool == ToolName::Kind {
            return self.tool_of(call);
        }
        str_at(call, "/title").or_else(|| str_at(call, "/name")).unwrap_or("tool").to_owned()
    }

    /// Report the narration streamed since the last tool call, if any.
    fn flush_said(&mut self, out: &mut Out) {
        let text = std::mem::take(&mut self.said);
        let text = text.trim();
        if !text.is_empty() {
            out.event(Event::Said {
                text: text.to_owned(),
                before: None,
            });
        }
    }

    /// A `tool_call_update`: the first one with an input, or the one that ends the call,
    /// reports a call that waited.
    fn tool_call_update(&mut self, u: &Value, out: &mut Out) {
        let Some(id) = str_at(u, "/toolCallId") else { return };
        let ended = matches!(str_at(u, "/status"), Some("completed" | "failed"));
        if !ended && raw_input(u).is_none() {
            return;
        }
        let input = self.input_of(u);
        if let Some(at) = self.calls.iter().position(|(call, ..)| call == id) {
            let (_, name, announced) = self.calls.remove(at);
            out.event(Event::tool(id, name, input.or(announced).as_ref()));
        } else if ended && self.seen.insert(id.to_owned()) {
            self.flush_said(out);
            let name = self.shown(u);
            out.event(Event::tool(id, name, input.as_ref()));
        }
        if ended && self.ended.insert(id.to_owned()) {
            let (ok, text, diff) = result::acp(u);
            out.event(Event::tool_end(id, Some(ok), &text, diff));
        }
    }

    /// Report the calls still waiting, as announced: their turn is over.
    fn flush_calls(&mut self, out: &mut Out) {
        for (id, name, input) in self.calls.drain(..) {
            out.event(Event::tool(&id, name, input.as_ref()));
        }
    }

    fn request(&mut self, method: &str, params: Value, kind: Pending, out: &mut Out) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        out.write(
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params }),
        );
    }

    /// Where a session is opened and with which tools.
    fn place(&self) -> Value {
        let servers = match &self.mcp {
            Some(m) => json!([{
                "name": "fleetos",
                "command": m.exe.display().to_string(),
                "args": ["mcp", "--kind", self.kind.as_str()],
                "env": m.env.iter().map(|(k, v)| json!({ "name": k, "value": v })).collect::<Vec<_>>(),
            }]),
            None => json!([]),
        };
        json!({ "cwd": self.cwd, "mcpServers": servers })
    }

    /// It has no session and will not get one: what it is given fails at once, with its reason.
    fn cannot_start(&mut self, error: &str, out: &mut Out) {
        let agent = self.kind.agent();
        let hint = agent.sign_in.as_deref().map(|s| format!(" If it is not signed in, {s}.")).unwrap_or_default();
        self.refused = Some(format!("{} could not open a session: {error}.{hint}", agent.name));
        self.ready = true;
        while let Some(c) = self.backlog.pop_front() {
            self.on_command(c, out);
        }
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
        self.seen.clear();
        self.ended.clear();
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
        let error = msg.get("error").filter(|e| !e.is_null());
        // Its own sentence, with what it adds to it.
        let error = error.map(|e| match (str_at(e, "/message"), e.get("data").filter(|d| !d.is_null())) {
            (Some(said), None) => said.to_owned(),
            _ => compact(e),
        });
        match kind {
            Pending::Init => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("initialize failed: {e}"),
                    });
                    self.cannot_start(&e, out);
                    return;
                }
                self.can_load = msg
                    .pointer("/result/agentCapabilities/loadSession")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match self.resume.clone() {
                    Some(session) if self.can_load => {
                        let mut params = self.place();
                        params["sessionId"] = json!(session);
                        self.request("session/load", params, Pending::LoadSession, out);
                    }
                    resume => {
                        if resume.is_some() {
                            out.event(Event::Note {
                                text: "ACP agent does not support loadSession; prior context was not kept".into(),
                            });
                        }
                        self.request("session/new", self.place(), Pending::NewSession, out);
                    }
                }
            }
            Pending::NewSession => {
                if let Some(e) = error {
                    out.event(Event::Note {
                        text: format!("session/new failed: {e}"),
                    });
                    self.cannot_start(&e, out);
                    return;
                }
                self.session = str_at(msg, "/result/sessionId").map(str::to_owned);
                self.opened(msg, out);
            }
            Pending::LoadSession => {
                if let Some(e) = error {
                    // A new session still does the work; without one nothing would.
                    out.event(Event::Note {
                        text: format!("its earlier session could not be opened, so it starts anew without what was said there: {e}"),
                    });
                    self.request("session/new", self.place(), Pending::NewSession, out);
                    return;
                }
                self.session = self.resume.clone();
                self.opened(msg, out);
            }
            Pending::SetModel => {
                match error {
                    Some(e) => out.event(Event::Note {
                        text: format!("model not set, using the default: {e}"),
                    }),
                    // An agent may answer `{}` even for a model it does not have and keep running
                    // its default, so an empty answer means the model asked for runs only when the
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
                // After a denial some agents end the turn at once with no text and some cancel the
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
                // Some agents end a turn as gone well when it could not even start.
                let nothing = text.trim().is_empty();
                let said_so = self.how.failed.as_deref().is_some_and(|f| text.trim_start().starts_with(f));
                let (outcome, text) = if outcome == Outcome::Done && self.seen.is_empty() && (nothing || said_so) {
                    let why = format!("{} ended its turn without saying or doing anything; is it signed in, with a model it may use?", self.kind.agent().name);
                    (Outcome::Failed, if nothing { why } else { text })
                } else {
                    (outcome, text)
                };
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

/// The name the policy knows a tool by, from an agent that names it. A tool of an MCP server is
/// `server.tool` there.
fn tool_named(name: &str) -> String {
    match name.split_once('.') {
        Some((server, tool)) => format!("mcp__{server}__{tool}"),
        None => name.to_owned(),
    }
}

/// The input of a tool call or of an update to one, when it has one.
fn raw_input(u: &Value) -> Option<&Value> {
    let input = u.get("rawInput").or_else(|| u.get("args"))?;
    let empty = input.is_null() || input.as_object().is_some_and(serde_json::Map::is_empty);
    (!empty).then_some(input)
}

/// The session option that is its model, when it has one.
fn model_option(response: &Value) -> Option<&Value> {
    let options = response.pointer("/result/configOptions")?.as_array()?;
    options.iter().find(|o| str_at(o, "/id") == Some("model"))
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

/// What `initialize` tells the agent of FleetOS.
pub(crate) fn hello() -> Value {
    json!({
        "protocolVersion": 1,
        // No fs or terminal: the agent uses its own tools, FleetOS only relays.
        "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
        "clientInfo": { "name": "fleetos", "version": env!("CARGO_PKG_VERSION") },
    })
}

/// The models a response that describes the session offers, as (id, name).
pub(crate) fn models_of(response: &Value) -> Vec<(String, String)> {
    let named = |list: &Value, id: &str| -> Vec<(String, String)> {
        let list = list.as_array().into_iter().flatten();
        list.filter_map(|m| {
            let id = str_at(m, id)?;
            Some((id.to_owned(), str_at(m, "/name").unwrap_or(id).to_owned()))
        })
        .collect()
    };
    match response.pointer("/result/models/availableModels") {
        Some(list) => named(list, "/modelId"),
        // Its values, which an agent may also put in groups.
        None => model_option(response).and_then(|o| o.get("options")).and_then(Value::as_array).map_or_else(Vec::new, |options| {
            options
                .iter()
                .flat_map(|o| match o.get("options") {
                    Some(group) => named(group, "/value"),
                    None => named(&json!([o]), "/value"),
                })
                .collect()
        }),
    }
}

/// The current model in a response that describes the session.
pub(crate) fn session_model(response: &Value) -> Option<String> {
    str_at(response, "/result/models/currentModelId")
        .or_else(|| str_at(model_option(response)?, "/currentValue"))
        .map(str::to_owned)
}

impl Protocol for Acp {
    fn args(&self) -> Vec<String> {
        let mut a = self.how.args.clone();
        if self.bypass {
            a.extend(self.how.bypass_args.iter().cloned());
        }
        a
    }

    fn env(&self) -> Vec<(String, String)> {
        let Some(how) = &self.how.config else {
            return Vec::new();
        };
        let mut config = serde_json::Map::new();
        if let Some(off) = how.server_off.as_ref().filter(|_| !self.mcp_off.is_empty()) {
            let servers: serde_json::Map<String, Value> = self
                .mcp_off
                .iter()
                .map(|name| (name.clone(), off.clone()))
                .collect();
            config.insert("mcp".into(), Value::Object(servers));
        }
        if let Some(ask) = how.ask.as_ref().filter(|_| !self.bypass) {
            config.extend(ask.clone());
        }
        if config.is_empty() {
            return Vec::new();
        }
        vec![(how.env.clone(), Value::Object(config).to_string())]
    }

    fn is_busy(&self) -> bool {
        self.turn.busy
    }

    fn on_start(&mut self, out: &mut Out) {
        self.request(
            "initialize",
            hello(),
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
                let tool = self.tool_of(&call);
                let asked = self.input_of(&call);
                let detail = asked.as_ref().map(compact).unwrap_or_default();
                let full = asked.as_ref().map(text_of).unwrap_or_default();
                let options = msg
                    .pointer("/params/options")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                // One without a flag of its own for bypass still asks: answered here then.
                if self.bypass && self.how.bypass_args.is_empty() {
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
        if let Some(why) = &self.refused {
            if matches!(cmd, Command::Prompt(_) | Command::Steer(_)) {
                out.event(Event::TurnEnded { outcome: Outcome::Failed, text: why.clone(), usage: None });
            }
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

    // spec: own-agents.AC-006
    #[test]
    fn the_driver_names_no_agent() {
        let source = include_str!("acp.rs");
        let driver = source.split("mod tests {").next().unwrap_or_default().to_lowercase();
        let words: Vec<&str> = driver.split(|c: char| !c.is_alphanumeric()).collect();
        for kind in AgentKind::ALL {
            let name = kind.agent().name.to_lowercase();
            for said in [kind.as_str(), name.as_str()] {
                assert!(!words.contains(&said), "the driver names {said}");
            }
        }
    }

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
        assert_eq!(tool_named("fleetos.fleetos_ask"), "mcp__fleetos__fleetos_ask");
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
                Event::Tool { name, detail, .. } => Some((name.as_str(), detail.as_str())),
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
