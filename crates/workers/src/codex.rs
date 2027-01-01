//! Codex as a persistent worker: `codex app-server` (JSON-RPC without the `jsonrpc` field).
//!
//! Checked on 2026-11-27 against codex-cli 0.172.0 and its `generate-json-schema` output:
//! `initialize` then the `initialized` notification, `thread/start`, `turn/start` returning the
//! turn id, `item/*` and `turn/completed` notifications, `turn/interrupt` and `turn/steer` taking
//! that turn id, and `item/commandExecution/requestApproval` answered with `{decision}`.
//! With `approvalPolicy: "untrusted"` a write such as `touch` asks for approval.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{
    Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, compact, count, result, str_at, text_of,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Init,
    ThreadStart,
    TurnStart,
    Other,
}

pub struct Codex {
    cwd: String,
    model: Option<String>,
    bypass: bool,
    resume: Option<String>,
    effort: Option<String>,
    mcp: Option<crate::Mcp>,
    mcp_off: Vec<String>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    thread: Option<String>,
    active_turn: Option<String>,
    /// Interrupt asked before turn/start answered with the turn id.
    interrupt_when_known: bool,
    ready: bool,
    backlog: Vec<Command>,
    turn: Turn,
    perms: HashMap<String, Value>,
    /// The note of a request of this task that was denied, if one was: a decline carries no
    /// message, so codex learns it from a follow-up prompt once the turn ends.
    denied: Option<String>,
    /// Whether this task's worker was already prompted to go on after a denial.
    followed_up: bool,
    /// The files of each file change under way, by item id: an approval request names only
    /// the item.
    changes: HashMap<String, Vec<Value>>,
    /// The thread's token total at the last `thread/tokenUsage/updated`.
    thread_tokens: Option<Usage>,
}

impl Codex {
    pub fn new(spec: &Spec) -> Self {
        Codex {
            cwd: spec.cwd.display().to_string(),
            model: spec.model.clone(),
            bypass: spec.bypass,
            resume: spec.resume.clone(),
            effort: spec.effort.clone(),
            mcp: spec.mcp.clone(),
            mcp_off: spec.user_mcp.off.clone(),
            next_id: 0,
            pending: HashMap::new(),
            thread: None,
            active_turn: None,
            interrupt_when_known: false,
            ready: false,
            backlog: Vec::new(),
            turn: Turn::default(),
            perms: HashMap::new(),
            denied: None,
            followed_up: false,
            changes: HashMap::new(),
            thread_tokens: None,
        }
    }

    fn request(&mut self, method: &str, params: Value, kind: Pending, out: &mut Out) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        out.write(json!({ "id": self.next_id, "method": method, "params": params }));
    }

    fn start_turn(&mut self, text: String, out: &mut Out) {
        self.turn.start();
        self.active_turn = None;
        let mut params = json!({
            "threadId": self.thread.clone().unwrap_or_default(),
            "input": [{ "type": "text", "text": text }],
        });
        if let Some(e) = &self.effort {
            params["effort"] = json!(e);
        }
        self.request("turn/start", params, Pending::TurnStart, out);
    }

    /// `thread/tokenUsage/updated` comes once per model call: `last` is that call and `total`
    /// the whole thread. The turn gets what `total` grew by, so a repeated line adds nothing.
    fn count_tokens(&mut self, msg: &Value) {
        let at = |ptr| msg.pointer(ptr).map(tokens);
        let (Some(total), Some(last)) = (
            at("/params/tokenUsage/total"),
            at("/params/tokenUsage/last"),
        ) else {
            return;
        };
        let before = self
            .thread_tokens
            .take()
            .unwrap_or_else(|| minus(&total, &last));
        if self.turn.busy {
            Usage::merge(&mut self.turn.usage, Some(minus(&total, &before)));
        }
        self.thread_tokens = Some(total);
    }

    fn interrupt(&mut self, out: &mut Out) {
        if !self.turn.busy {
            return;
        }
        self.turn.cancelling = true;
        match self.active_turn.clone() {
            Some(t) => {
                let tid = self.thread.clone().unwrap_or_default();
                self.request(
                    "turn/interrupt",
                    json!({ "threadId": tid, "turnId": t }),
                    Pending::Other,
                    out,
                );
            }
            None => self.interrupt_when_known = true,
        }
        for (_, id) in self.perms.drain() {
            out.write(json!({ "id": id, "result": { "decision": "cancel" } }));
        }
    }
}

/// The end of a call, from the item that is completed; `None` for an item that is no call.
fn tool_end(item: &Value) -> Option<Event> {
    let (text, diff) = match str_at(item, "/type")? {
        "commandExecution" => (str_at(item, "/aggregatedOutput").unwrap_or("").to_owned(), Vec::new()),
        "fileChange" => (String::new(), result::codex_diff(&item["changes"])),
        "mcpToolCall" => {
            let said = item.pointer("/result/content").map(result::blocks);
            (said.or_else(|| str_at(item, "/error/message").map(str::to_owned)).unwrap_or_default(), Vec::new())
        }
        _ => return None,
    };
    let ok = str_at(item, "/status").map(|s| s == "completed" && item.get("exitCode").and_then(Value::as_i64).unwrap_or(0) == 0);
    Some(Event::tool_end(str_at(item, "/id").unwrap_or_default(), ok, &text, diff))
}

/// Codex counts cached tokens inside `inputTokens`, and sends no cost.
fn tokens(v: &Value) -> Usage {
    let cached = count(v, "cachedInputTokens") + count(v, "cacheWriteInputTokens");
    Usage {
        input_tokens: count(v, "inputTokens").saturating_sub(cached),
        output_tokens: count(v, "outputTokens"),
        cached_tokens: cached,
        cost_usd: None,
    }
}

fn minus(a: &Usage, b: &Usage) -> Usage {
    Usage {
        input_tokens: a.input_tokens.saturating_sub(b.input_tokens),
        output_tokens: a.output_tokens.saturating_sub(b.output_tokens),
        cached_tokens: a.cached_tokens.saturating_sub(b.cached_tokens),
        cost_usd: None,
    }
}

/// The files a `fileChange` item touches, as `{path, kind}` and with the diff when `diffs`:
/// its `changes` are `{path, kind: {type, move_path}, diff}`. A move's destination is a file
/// of its own, so whoever decides sees it as a path.
fn changed_files(changes: &[Value], diffs: bool) -> Vec<Value> {
    let mut files = Vec::new();
    for change in changes {
        let mut file = json!({
            "path": change.get("path"),
            "kind": change.pointer("/kind/type").or_else(|| change.get("kind")),
        });
        if diffs && let Some(diff) = change.get("diff") {
            file["diff"] = diff.clone();
        }
        files.push(file);
        if let Some(to) = str_at(change, "/kind/move_path") {
            files.push(json!({ "path": to, "kind": "move_target" }));
        }
    }
    files
}

fn toml_str(v: &str) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
}

impl Protocol for Codex {
    fn is_busy(&self) -> bool {
        self.turn.busy
    }

    fn args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if let Some(m) = &self.mcp {
            let envs: Vec<String> = m
                .env
                .iter()
                .map(|(k, v)| format!("{k}={}", toml_str(v)))
                .collect();
            a.extend([
                "-c".to_owned(),
                format!(
                    "mcp_servers.fleetos.command={}",
                    toml_str(&m.exe.display().to_string())
                ),
                "-c".to_owned(),
                r#"mcp_servers.fleetos.args=["mcp","--kind","codex"]"#.to_owned(),
                "-c".to_owned(),
                format!("mcp_servers.fleetos.env={{{}}}", envs.join(",")),
                "-c".to_owned(),
                r#"mcp_servers.fleetos.default_tools_approval_mode="approve""#.to_owned(),
            ]);
        }
        for name in &self.mcp_off {
            a.extend(["-c".to_owned(), format!("mcp_servers.{name}.enabled=false")]);
        }
        a.push("app-server".to_owned());
        a
    }

    fn on_start(&mut self, out: &mut Out) {
        self.request(
            "initialize",
            json!({ "clientInfo": { "name": "fleetos", "version": env!("CARGO_PKG_VERSION") } }),
            Pending::Init,
            out,
        );
    }

    fn on_line(&mut self, msg: Value, out: &mut Out) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned().filter(|i| !i.is_null());
        match (method, id) {
            (None, Some(id)) => {
                let Some(kind) = id.as_u64().and_then(|n| self.pending.remove(&n)) else {
                    return;
                };
                let error = msg.get("error").filter(|e| !e.is_null()).map(compact);
                match kind {
                    Pending::Init => {
                        out.write(json!({ "method": "initialized" }));
                        let mut p = json!({
                            "cwd": self.cwd,
                            // Ask the supervisor before anything beyond reading; writes in the
                            // workspace are allowed once approved.
                            "approvalPolicy": "untrusted",
                            "sandbox": "workspace-write",
                        });
                        if self.bypass {
                            p["approvalPolicy"] = json!("never");
                            p["sandbox"] = json!("danger-full-access");
                        }
                        if let Some(m) = &self.model {
                            p["model"] = json!(m);
                        }
                        if let Some(thread) = &self.resume {
                            self.request(
                                "thread/resume",
                                if self.bypass {
                                    json!({
                                        "threadId": thread,
                                        "approvalPolicy": "never",
                                        "sandbox": "danger-full-access",
                                    })
                                } else {
                                    json!({"threadId": thread})
                                },
                                Pending::ThreadStart,
                                out,
                            );
                        } else {
                            self.request("thread/start", p, Pending::ThreadStart, out);
                        }
                    }
                    Pending::ThreadStart => {
                        if let Some(e) = error {
                            out.event(Event::Note {
                                text: format!("thread/start failed: {e}"),
                            });
                            return;
                        }
                        self.thread = str_at(&msg, "/result/thread/id").map(str::to_owned);
                        self.ready = true;
                        // Answered by thread/start and thread/resume alike.
                        out.event(Event::Ready {
                            session: self.thread.clone(),
                            model: str_at(&msg, "/result/model").map(str::to_owned),
                        });
                        for c in std::mem::take(&mut self.backlog) {
                            self.on_command(c, out);
                        }
                    }
                    Pending::TurnStart => {
                        if let Some(e) = error {
                            if let Some(next) = self.turn.end(Outcome::Failed, e, None, out) {
                                self.start_turn(next, out);
                            }
                            return;
                        }
                        self.active_turn = str_at(&msg, "/result/turn/id").map(str::to_owned);
                        if std::mem::take(&mut self.interrupt_when_known) {
                            self.turn.cancelling = false;
                            self.interrupt(out);
                        }
                    }
                    Pending::Other => {
                        if let Some(e) = error {
                            out.event(Event::Note { text: e });
                        }
                    }
                }
            }
            (Some(m), Some(id)) if m.ends_with("requestApproval") => {
                let p = msg.get("params").cloned().unwrap_or(Value::Null);
                // A file change request names its item, with a reason and a grant root that
                // are often null (real run, 2026-11-30); the paths came in `item/started`.
                let files = str_at(&p, "/itemId").and_then(|item| self.changes.get(item));
                let (detail, full) = match files {
                    Some(changes) if m == "item/fileChange/requestApproval" => {
                        let asked = |diffs| {
                            let mut asked = json!({ "changes": changed_files(changes, diffs) });
                            for key in ["reason", "grantRoot"] {
                                if let Some(v) = p.get(key).filter(|v| !v.is_null()) {
                                    asked[key] = v.clone();
                                }
                            }
                            asked
                        };
                        (compact(&asked(false)), text_of(&asked(true)))
                    }
                    _ => {
                        let asked = p.get("command").or_else(|| p.get("reason")).unwrap_or(&p);
                        (compact(asked), text_of(asked))
                    }
                };
                let request = format!("codex-{}", compact(&id));
                self.perms.insert(request.clone(), id);
                let tool = m
                    .trim_start_matches("item/")
                    .trim_end_matches("/requestApproval")
                    .to_owned();
                out.event(Event::ApprovalNeeded {
                    request,
                    tool,
                    detail,
                    full,
                });
            }
            (Some(_), Some(id)) => {
                out.write(json!({ "id": id, "error": { "code": -32601, "message": "not supported by fleetos" } }));
            }
            (Some("thread/tokenUsage/updated"), None) => self.count_tokens(&msg),
            (Some("item/started"), None) => {
                let item = msg.pointer("/params/item").cloned().unwrap_or(Value::Null);
                let call = str_at(&item, "/id").unwrap_or_default();
                match str_at(&item, "/type") {
                    Some("commandExecution") => {
                        out.event(Event::tool(call, "command", item.get("command")));
                    }
                    Some("fileChange") => {
                        if let (Some(id), Some(changes)) = (
                            str_at(&item, "/id"),
                            item.get("changes").and_then(Value::as_array),
                        ) {
                            self.changes.insert(id.to_owned(), changes.clone());
                        }
                        out.event(Event::tool(call, "file_change", None));
                    }
                    Some("mcpToolCall") => {
                        let (server, tool) = (str_at(&item, "/server"), str_at(&item, "/tool"));
                        let name = format!("{}/{}", server.unwrap_or("mcp"), tool.unwrap_or("tool"));
                        out.event(Event::tool(call, name, item.get("arguments")));
                    }
                    _ => {}
                }
            }
            (Some("item/completed"), None) => {
                if let Some(id) = str_at(&msg, "/params/item/id") {
                    self.changes.remove(id);
                }
                if let Some(end) = msg.pointer("/params/item").and_then(tool_end) {
                    out.event(end);
                }
                if str_at(&msg, "/params/item/type") == Some("agentMessage")
                    && let Some(t) = str_at(&msg, "/params/item/text")
                {
                    if !t.trim().is_empty() {
                        out.event(Event::Said {
                            text: t.trim().to_owned(),
                            before: None,
                        });
                    }
                    self.turn.text = t.to_owned();
                }
            }
            (Some("turn/completed"), None) => {
                let status = str_at(&msg, "/params/turn/status").unwrap_or("completed");
                let outcome = match status {
                    "interrupted" => Outcome::Cancelled,
                    "failed" => Outcome::Failed,
                    _ => Outcome::Done,
                };
                let mut text = std::mem::take(&mut self.turn.text);
                if outcome == Outcome::Failed && text.is_empty() {
                    text = msg
                        .pointer("/params/turn/error")
                        .map(compact)
                        .unwrap_or_default();
                }
                self.active_turn = None;
                // A decline ends the request only: codex goes on or ends its turn without knowing
                // why, and it does not retry the other commands of a held chain (seen live
                // 2026-12-01). Once per task it is told what was denied and asked to go on.
                if outcome == Outcome::Done
                    && !self.followed_up
                    && let Some(why) = self.denied.take()
                {
                    self.followed_up = true;
                    out.event(Event::Note {
                        text: "a request was denied in this turn; asked the worker to go on \
                               without it"
                            .into(),
                    });
                    self.start_turn(crate::go_on_after_denial(&why), out);
                    return;
                }
                if let Some(next) = self.turn.end(outcome, text, None, out) {
                    self.start_turn(next, out);
                }
            }
            _ => {}
        }
    }

    fn on_command(&mut self, cmd: Command, out: &mut Out) {
        if !self.ready {
            self.backlog.push(cmd);
            return;
        }
        match cmd {
            Command::Prompt(t) => {
                self.denied = None;
                self.followed_up = false;
                self.start_turn(t, out)
            }
            Command::StopBackground | Command::Defer { .. } => {}
            Command::Cancel => {
                self.turn.after = None;
                self.interrupt(out);
            }
            Command::Steer(t) => match (self.turn.busy, self.active_turn.clone()) {
                (true, Some(turn)) => {
                    let tid = self.thread.clone().unwrap_or_default();
                    self.request(
                        "turn/steer",
                        json!({ "threadId": tid, "expectedTurnId": turn, "input": [{ "type": "text", "text": t }] }),
                        Pending::Other,
                        out,
                    );
                    out.event(Event::Note {
                        text: "steered the running turn".into(),
                    });
                }
                (true, None) => {
                    self.turn.after = Some(t);
                    self.interrupt(out);
                }
                (false, _) => self.start_turn(t, out),
            },
            Command::Answer {
                request,
                allow,
                note,
            } => match self.perms.remove(&request) {
                Some(id) => {
                    if !allow {
                        self.denied =
                            Some(note.unwrap_or_else(|| "denied by the supervisor".into()));
                    }
                    let decision = if allow { "accept" } else { "decline" };
                    out.write(json!({ "id": id, "result": { "decision": decision } }));
                }
                None => out.event(Event::Note {
                    text: format!("no open permission request {request}"),
                }),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Step, captured, run, spec, usage, usages};
    use fleetos_proto::AgentKind;

    fn ready() -> Vec<Step> {
        vec![
            Step::Line(json!({ "id": 1, "result": { "userAgent": "x" } })),
            Step::Line(json!({ "id": 2, "result": { "thread": { "id": "T1" } } })),
        ]
    }

    #[test]
    fn a_denial_gets_one_follow_up_prompt_when_the_turn_ends() {
        let mut p = Codex::new(&spec(AgentKind::Codex));
        let mut steps = ready();
        steps.extend([
            Step::Cmd(Command::Prompt("commit and push".into())),
            Step::Line(json!({ "id": 3, "result": { "turn": { "id": "U1" } } })),
            Step::Line(json!({ "id": 9, "method": "item/commandExecution/requestApproval",
                "params": { "threadId": "T1", "turnId": "U1", "itemId": "e1", "command": "git add x && git commit -m x && git push" } })),
            Step::Cmd(Command::Answer { request: "codex-9".into(), allow: false, note: Some("held: cmd:git push *".into()) }),
            Step::Line(json!({ "method": "turn/completed", "params": { "turn": { "id": "U1", "status": "completed" } } })),
        ]);
        let (writes, events) = run(&mut p, steps);
        assert!(writes.contains(&json!({ "id": 9, "result": { "decision": "decline" } })));
        let follow = writes
            .iter()
            .filter(|w| w["method"] == "turn/start")
            .nth(1)
            .expect("a follow-up turn");
        let text = follow["params"]["input"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("held: cmd:git push *") && text.contains("do those now"),
            "{text}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::TurnEnded { .. })),
            "{events:?}"
        );
    }

    #[test]
    fn bypass_starts_and_resumes_a_thread_without_approvals_or_sandbox() {
        let s = crate::Spec {
            bypass: true,
            ..spec(AgentKind::Codex)
        };
        let (writes, _) = run(&mut Codex::new(&s), ready());
        assert_eq!(writes[2]["params"]["approvalPolicy"], json!("never"));
        assert_eq!(writes[2]["params"]["sandbox"], json!("danger-full-access"));
        let s = crate::Spec {
            resume: Some("T0".into()),
            ..s
        };
        let (writes, _) = run(&mut Codex::new(&s), ready());
        assert_eq!(writes[2]["method"], json!("thread/resume"));
        assert_eq!(writes[2]["params"]["approvalPolicy"], json!("never"));
    }

    #[test]
    fn approval_steer_and_interrupt_use_the_live_turn_id() {
        let mut p = Codex::new(&spec(AgentKind::Codex));
        let mut steps = ready();
        steps.extend([
            Step::Cmd(Command::Prompt("touch x".into())),
            Step::Line(json!({ "id": 3, "result": { "turn": { "id": "U1" } } })),
            // Shape from a real codex app-server run.
            Step::Line(json!({ "id": 0, "method": "item/commandExecution/requestApproval",
                "params": { "kind": "command", "threadId": "T1", "turnId": "U1", "itemId": "e1", "command": "/bin/zsh -lc 'touch x'" } })),
            Step::Cmd(Command::Answer { request: "codex-0".into(), allow: true, note: None }),
            Step::Line(json!({ "method": "item/completed", "params": { "item": { "type": "agentMessage", "text": "DONE" } } })),
            Step::Line(json!({ "method": "turn/completed", "params": { "turn": { "id": "U1", "status": "completed" } } })),
            Step::Cmd(Command::Prompt("count".into())),
            Step::Line(json!({ "id": 4, "result": { "turn": { "id": "U2" } } })),
            Step::Cmd(Command::Steer("stop".into())),
            Step::Cmd(Command::Cancel),
            Step::Line(json!({ "method": "turn/completed", "params": { "turn": { "id": "U2", "status": "interrupted" } } })),
        ]);
        let (writes, events) = run(&mut p, steps);
        assert_eq!(writes[1], json!({ "method": "initialized" }));
        assert_eq!(writes[2]["params"]["approvalPolicy"], json!("untrusted"));
        assert!(writes.contains(&json!({ "id": 0, "result": { "decision": "accept" } })));
        let steer = writes
            .iter()
            .find(|w| w["method"] == "turn/steer")
            .expect("steer");
        assert_eq!(steer["params"]["expectedTurnId"], json!("U2"));
        let int = writes
            .iter()
            .find(|w| w["method"] == "turn/interrupt")
            .expect("interrupt");
        assert_eq!(int["params"]["turnId"], json!("U2"));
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
                (Outcome::Done, "DONE".into()),
                (Outcome::Cancelled, String::new())
            ]
        );
    }

    /// `item/started` and the approval request of a real codex file change (2026-11-30): the
    /// request has only the item id, a null reason and a null grant root.
    #[test]
    fn a_file_change_approval_names_the_files_of_its_item() {
        let lines = captured(include_str!("../tests/fixtures/codex-file-change.jsonl"));
        let [started, request] = &lines[..] else {
            panic!("two lines");
        };
        assert_eq!(request["params"]["reason"], json!(null));
        let approval = |steps: Vec<Step>| {
            let mut p = Codex::new(&spec(AgentKind::Codex));
            let mut all = ready();
            all.push(Step::Cmd(Command::Prompt("edit".into())));
            all.extend(steps);
            let (_, events) = run(&mut p, all);
            events
                .into_iter()
                .find_map(|e| match e {
                    Event::ApprovalNeeded {
                        tool, detail, full, ..
                    } => Some((tool, detail, full)),
                    _ => None,
                })
                .expect("an approval")
        };
        let (tool, detail, full) = approval(vec![
            Step::Line(started.clone()),
            Step::Line(request.clone()),
        ]);
        assert_eq!(tool, "fileChange");
        assert_eq!(
            detail,
            r#"{"changes":[{"kind":"update","path":"/tmp/fleetos-w1/cx/cxproj/a.txt"},{"kind":"update","path":"/tmp/fleetos-w1/cx/outside/b.txt"}]}"#
        );
        // The whole request has the diffs as well.
        let full: Value = serde_json::from_str(&full).expect("json");
        assert_eq!(
            full["changes"][0]["path"],
            json!("/tmp/fleetos-w1/cx/cxproj/a.txt")
        );
        assert_eq!(
            full["changes"][0]["diff"],
            json!("@@ -1 +1 @@\n-hello\n+goodbye\n")
        );
        assert_eq!(
            full["changes"][1]["path"],
            json!("/tmp/fleetos-w1/cx/outside/b.txt")
        );

        // A move names where the file goes, and a reason or grant root that is given stays.
        let moved = json!({ "method": "item/started", "params": { "item": { "type": "fileChange", "id": "i1",
            "changes": [{ "path": "/w/a", "kind": { "type": "update", "move_path": "/etc/b" }, "diff": "" }] } } });
        let asks = json!({ "id": 5, "method": "item/fileChange/requestApproval",
            "params": { "itemId": "i1", "reason": "outside the workspace", "grantRoot": "/etc" } });
        let (_, detail, _) = approval(vec![Step::Line(moved), Step::Line(asks.clone())]);
        assert_eq!(
            detail,
            r#"{"changes":[{"kind":"update","path":"/w/a"},{"kind":"move_target","path":"/etc/b"}],"grantRoot":"/etc","reason":"outside the workspace"}"#
        );

        // Without the item, the request is shown as before: its reason.
        let (_, detail, full) = approval(vec![Step::Line(asks)]);
        assert_eq!(
            (detail.as_str(), full.as_str()),
            ("outside the workspace", "outside the workspace")
        );
    }

    #[test]
    fn interrupt_before_the_turn_id_is_known_is_sent_once_it_is() {
        let mut p = Codex::new(&spec(AgentKind::Codex));
        let mut steps = ready();
        steps.extend([
            Step::Cmd(Command::Prompt("count".into())),
            Step::Cmd(Command::Cancel),
            Step::Line(json!({ "id": 3, "result": { "turn": { "id": "U9" } } })),
        ]);
        let (writes, _) = run(&mut p, steps);
        let int = writes
            .iter()
            .find(|w| w["method"] == "turn/interrupt")
            .expect("interrupt");
        assert_eq!(int["params"]["turnId"], json!("U9"));
    }

    #[test]
    fn the_model_comes_from_the_captured_thread_start_response() {
        let mut p = Codex::new(&spec(AgentKind::Codex));
        let line = captured(include_str!("../tests/fixtures/codex-model.jsonl")).remove(0);
        let init = Step::Line(json!({ "id": 1, "result": { "userAgent": "x" } }));
        let (_, events) = run(&mut p, vec![init, Step::Line(line)]);
        assert_eq!(
            events,
            [Event::Ready {
                session: Some("01a225b4-3859-7582-8f0b-2c05b966fb38".into()),
                model: Some("gpt-6-luna".into()),
            }]
        );
    }

    #[test]
    fn usage_from_captured_token_lines_is_summed_per_turn() {
        let mut p = Codex::new(&spec(AgentKind::Codex));
        let lines = captured(include_str!("../tests/fixtures/codex-usage.jsonl"));
        let done = |id: &str| {
            Step::Line(
                json!({ "method": "turn/completed", "params": { "turn": { "id": id, "status": "completed" } } }),
            )
        };
        let mut steps = ready();
        // The first turn made two model calls; the second line is repeated on purpose.
        steps.extend([
            Step::Cmd(Command::Prompt("one".into())),
            Step::Line(lines[0].clone()),
            Step::Line(lines[1].clone()),
            Step::Line(lines[1].clone()),
            done("U1"),
            Step::Cmd(Command::Prompt("two".into())),
            Step::Line(lines[2].clone()),
            done("U2"),
        ]);
        assert_eq!(
            usages(&run(&mut p, steps).1),
            [
                Some(usage(11_574, 38, 25_856, None)),
                Some(usage(200, 6, 18_560, None)),
            ]
        );
    }

    #[test]
    fn resumes_existing_thread_instead_of_starting_one() {
        let mut s = spec(AgentKind::Codex);
        s.resume = Some("T-old".into());
        let mut p = Codex::new(&s);
        let (writes, events) = run(
            &mut p,
            vec![
                Step::Line(json!({"id":1,"result":{"userAgent":"x"}})),
                Step::Line(json!({"id":2,"result":{"thread":{"id":"T-old"}}})),
            ],
        );
        assert_eq!(
            writes
                .iter()
                .find(|w| w.get("method") == Some(&json!("thread/resume")))
                .expect("thread resume")["params"]["threadId"],
            json!("T-old")
        );
        assert!(
            !writes
                .iter()
                .any(|w| w.get("method") == Some(&json!("thread/start")))
        );
        assert!(events.contains(&Event::Ready {
            session: Some("T-old".into()),
            model: None,
        }));
    }
}
