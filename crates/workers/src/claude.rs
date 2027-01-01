//! Claude Code as a persistent worker: `claude -p` with stream-json in and out.
//!
//! Checked on 2026-11-27: an `initialize` control request answered by a `control_response`;
//! user messages start turns and each turn ends with one `result`; an `interrupt` control
//! request stops the running turn and the session takes the next message; with
//! `--permission-prompt-tool stdio` a gated tool call arrives as a `can_use_tool` control request
//! (`--permission-prompts host` alone denied it without asking). A user message sent mid-turn is
//! queued until the turn ends, so steering interrupts first.
//!
//! Checked on 2026-11-30 (2.1.332): when a command left in the background ends, the CLI starts
//! a turn of its own, whose `result` has `origin.kind` `task-notification`. A user message sent
//! meanwhile is either taken into that turn, at its next tool result, or run after it. With
//! `--replay-user-messages` each is echoed (`isReplay`) when it is taken up, so such a `result`
//! that comes before the echo is not the answer to it.
//!
//! Checked on 2026-11-30 (Haiku): `system` `background_tasks_changed` carries the whole list of
//! the session's running background jobs (`tasks`, each with a `description`) whenever it
//! changes, and an empty list once the last one has ended; the CLI's own `task-notification`
//! turn follows. A turn that ends with jobs still running is the work going on, not done: the
//! turn stays open, and the turn the CLI starts when they have ended is the one that ends it.
//!
//! Checked on 2026-12-01 (2.1.333): the control protocol takes `{"type":"control_request",
//! "request_id":..,"request":{"subtype":"stop_task","task_id":..}}` (answered by a
//! `control_response`); the task ids are the `task_id`s of `background_tasks_changed`. That is how
//! a waiting turn is ended without killing the CLI: the jobs are stopped, the task ends. The CLI
//! may then still send an empty job list and a `task-notification` result of its own; with no
//! turn running, that result is dropped.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{
    Command, Event, Out, Outcome, Protocol, Spec, Turn, Usage, compact, count, result, str_at, text_of,
};

pub struct Claude {
    model: Option<String>,
    bypass: bool,
    /// No `--strict-mcp-config`: every server of the user's own session.
    mcp_all: bool,
    effort: Option<String>,
    mcp: Option<crate::Mcp>,
    user_mcp: Option<std::path::PathBuf>,
    /// Kept servers whose tools are allowed without asking.
    allow_mcp: Vec<String>,
    resume: Option<String>,
    session: Option<String>,
    ready: bool,
    backlog: Vec<Command>,
    turn: Turn,
    next: u64,
    /// can_use_tool request id -> the tool input, echoed back on allow.
    perms: HashMap<String, Value>,
    /// `total_cost_usd` of the last `result`: it sums the whole session.
    session_cost: f64,
    /// Messages written that the CLI has not echoed as taken up.
    unseen: Vec<String>,
    /// The session's running background jobs: (task id, description).
    background: Vec<(String, String)>,
    /// Jobs were stopped: the CLI's own `task-notification` result may still arrive, and is
    /// dropped while no turn runs.
    stopped: bool,
    /// A turn ended with background jobs running: it stays open until they have ended and the
    /// CLI's own turn after them has ended too. Its text so far.
    waiting: Option<String>,
}

impl Claude {
    pub fn new(spec: &Spec) -> Self {
        Claude {
            model: spec.model.clone(),
            bypass: spec.bypass,
            mcp_all: spec.mcp_all,
            effort: spec.effort.clone(),
            mcp: spec.mcp.clone(),
            user_mcp: spec.user_mcp.config.clone(),
            allow_mcp: spec.user_mcp.allow.clone(),
            resume: spec.resume.clone(),
            session: None,
            ready: false,
            backlog: Vec::new(),
            turn: Turn::default(),
            next: 0,
            perms: HashMap::new(),
            session_cost: 0.0,
            unseen: Vec::new(),
            background: Vec::new(),
            stopped: false,
            waiting: None,
        }
    }

    fn user(&mut self, text: String, out: &mut Out) {
        self.turn.start();
        self.send(text, out);
    }

    fn send(&mut self, text: String, out: &mut Out) {
        self.unseen.push(text.clone());
        out.write(json!({
            "type": "user",
            "message": { "role": "user", "content": text },
            "parent_tool_use_id": null,
            "session_id": "",
        }));
    }

    /// The usage of the turn that this `result` ends. Its token counts are per turn.
    fn turn_usage(&mut self, result: &Value) -> Option<Usage> {
        let u = result.get("usage")?;
        let cost_usd = result
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .map(|total| {
                let turn = (total - self.session_cost).max(0.0);
                self.session_cost = self.session_cost.max(total);
                turn
            });
        Some(Usage {
            input_tokens: count(u, "input_tokens"),
            output_tokens: count(u, "output_tokens"),
            cached_tokens: count(u, "cache_read_input_tokens")
                + count(u, "cache_creation_input_tokens"),
            cost_usd,
        })
    }

    /// Ask the CLI to stop every known background job, and forget them.
    fn stop_jobs(&mut self, out: &mut Out) {
        if self.background.is_empty() {
            return;
        }
        let jobs = std::mem::take(&mut self.background);
        for (id, _) in &jobs {
            self.next += 1;
            out.write(json!({
                "type": "control_request",
                "request_id": format!("fleetos-stop-{}", self.next),
                "request": { "subtype": "stop_task", "task_id": id },
            }));
        }
        self.stopped = true;
        let names: Vec<&str> = jobs.iter().map(|(_, d)| d.as_str()).collect();
        out.event(Event::Note {
            text: format!(
                "stopped {} background job(s): {}",
                jobs.len(),
                names.join("; ")
            ),
        });
    }

    fn interrupt(&mut self, out: &mut Out) {
        if !self.turn.busy {
            return;
        }
        self.turn.cancelling = true;
        self.next += 1;
        out.write(json!({
            "type": "control_request",
            "request_id": format!("fleetos-int-{}", self.next),
            "request": { "subtype": "interrupt" },
        }));
        for (id, _) in self.perms.drain() {
            out.write(deny(&id, "the task was cancelled"));
        }
    }
}

/// The MCP servers a claude worker starts with, headless or in a terminal: fleetos itself and
/// the kept servers of the user's own config. `--strict-mcp-config` goes with them.
pub(crate) fn mcp_args(
    mcp: Option<&crate::Mcp>,
    user_mcp: Option<&std::path::Path>,
    allow_mcp: &[String],
) -> Vec<String> {
    let mut a = Vec::new();
    if let Some(m) = mcp {
        let env: serde_json::Map<String, Value> =
            m.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let cfg = json!({ "mcpServers": { "fleetos": {
            "command": m.exe.display().to_string(),
            "args": ["mcp", "--kind", "claude"],
            "env": env,
        }}});
        a.extend(["--mcp-config".into(), cfg.to_string()]);
        a.extend(["--allowedTools".into(), "mcp__fleetos".into()]);
    }
    if let Some(file) = user_mcp {
        a.extend(["--mcp-config".into(), file.display().to_string()]);
        for server in allow_mcp {
            a.extend(["--allowedTools".into(), format!("mcp__{server}")]);
        }
    }
    a
}

fn deny(id: &str, why: &str) -> Value {
    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id,
        "response": { "behavior": "deny", "message": why } } })
}

pub(crate) fn approval_detail(input: &Value) -> String {
    let full = compact(input);
    if full.chars().count() <= 300 || !full.ends_with("...") {
        return full;
    }
    if let Some(obj) = input.as_object() {
        for key in ["file_path", "notebook_path"] {
            if let Some(p) = obj.get(key).and_then(Value::as_str) {
                return json!({ key: p }).to_string();
            }
        }
        if let Some(cmd) = obj.get("command").and_then(Value::as_str)
            && cmd.chars().count() <= 2000
        {
            return json!({ "command": cmd }).to_string();
        }
    }
    full
}

impl Protocol for Claude {
    fn is_busy(&self) -> bool {
        self.turn.busy
    }

    fn args(&self) -> Vec<String> {
        let mut a: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--replay-user-messages",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // None of the user's, plugins' or claude.ai's servers: only those given here. Unless it
        // is to have them all.
        if !self.mcp_all {
            a.push("--strict-mcp-config".into());
        }
        if self.bypass {
            a.push("--dangerously-skip-permissions".into());
        } else {
            a.extend(["--permission-prompt-tool".into(), "stdio".into()]);
        }
        if let Some(m) = &self.model {
            a.extend(["--model".into(), m.clone()]);
        }
        if let Some(s) = &self.resume {
            a.extend(["--resume".into(), s.clone()]);
        }
        if let Some(e) = &self.effort {
            a.extend(["--effort".into(), e.clone()]);
        }
        a.extend(mcp_args(
            self.mcp.as_ref(),
            self.user_mcp.as_deref(),
            &self.allow_mcp,
        ));
        a
    }

    fn on_start(&mut self, out: &mut Out) {
        out.write(json!({
            "type": "control_request",
            "request_id": "fleetos-init",
            "request": { "subtype": "initialize", "hooks": null },
        }));
    }

    fn on_line(&mut self, msg: Value, out: &mut Out) {
        match str_at(&msg, "/type") {
            Some("control_response")
                if str_at(&msg, "/response/request_id") == Some("fleetos-init") =>
            {
                self.ready = true;
                // The model is only told by `system`/`init`, after the first prompt.
                out.event(Event::Ready {
                    session: self.session.clone(),
                    model: None,
                });
                for c in std::mem::take(&mut self.backlog) {
                    self.on_command(c, out);
                }
            }
            Some("control_request") => {
                let id = str_at(&msg, "/request_id").unwrap_or("").to_owned();
                let req = msg.get("request").cloned().unwrap_or(Value::Null);
                if str_at(&req, "/subtype") == Some("can_use_tool") {
                    let input = req.get("input").cloned().unwrap_or(json!({}));
                    out.event(Event::ApprovalNeeded {
                        request: id.clone(),
                        tool: str_at(&req, "/tool_name").unwrap_or("tool").to_owned(),
                        detail: approval_detail(&input),
                        full: text_of(&input),
                    });
                    self.perms.insert(id, input);
                } else {
                    out.write(
                        json!({ "type": "control_response", "response": { "subtype": "error",
                        "request_id": id, "error": "not supported by fleetos" } }),
                    );
                }
            }
            Some("assistant") => {
                let blocks = msg
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for b in blocks {
                    match str_at(&b, "/type") {
                        Some("tool_use") => out.event(Event::tool(
                            str_at(&b, "/id").unwrap_or_default(),
                            str_at(&b, "/name").unwrap_or("tool"),
                            b.get("input"),
                        )),
                        Some("text") => {
                            let text = str_at(&b, "/text").unwrap_or("").trim();
                            if !text.is_empty() {
                                out.event(Event::Said {
                                    text: text.to_owned(),
                                    before: None,
                                });
                            }
                        }
                        _ => {}
                    }
                }
                // Each model call's input, the whole context it read: fresh, cached and
                // written to the cache.
                if let Some(u) = msg.pointer("/message/usage") {
                    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                    let tokens = n("input_tokens")
                        + n("cache_read_input_tokens")
                        + n("cache_creation_input_tokens");
                    if tokens > 0 {
                        out.event(Event::Context { tokens });
                    }
                }
            }
            Some("user") if msg.get("isReplay") != Some(&Value::Bool(true)) => {
                result::claude_ends(&msg).into_iter().for_each(|(_, end)| out.event(end));
            }
            Some("system") if str_at(&msg, "/subtype") == Some("background_tasks_changed") => {
                self.background = msg
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map(|tasks| {
                        tasks
                            .iter()
                            .map(|t| {
                                (
                                    str_at(t, "/task_id").unwrap_or("").to_owned(),
                                    str_at(t, "/description").unwrap_or("a job").to_owned(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            }
            Some("system") if str_at(&msg, "/subtype") == Some("init") => {
                if let Some(sid) = str_at(&msg, "/session_id") {
                    self.session = Some(sid.to_owned());
                    out.event(Event::Ready {
                        session: self.session.clone(),
                        model: str_at(&msg, "/model").map(str::to_owned),
                    });
                    out.event(Event::Note {
                        text: format!("session {sid}"),
                    });
                }
            }
            Some("user") if msg.get("isReplay") == Some(&Value::Bool(true)) => {
                let content = msg.pointer("/message/content").and_then(Value::as_str);
                let seen = self.unseen.iter().position(|m| Some(m.as_str()) == content);
                if let Some(seen) = seen {
                    self.unseen.remove(seen);
                    // The interrupt that came before this ended another turn.
                    if self.turn.cancelling && self.turn.after.is_none() {
                        self.interrupt(out);
                    }
                }
            }
            Some("result") => {
                let failed = msg
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let text = str_at(&msg, "/result").unwrap_or("").to_owned();
                let usage = self.turn_usage(&msg);
                let own = str_at(&msg, "/origin/kind") == Some("task-notification");
                if own && !self.unseen.is_empty() {
                    // The CLI's own turn ended with our message still to be answered.
                    Usage::merge(&mut self.turn.usage, usage);
                    // A steer interrupted that turn: it goes after the message it steers.
                    if let Some(steer) = self.turn.after.take() {
                        self.turn.cancelling = false;
                        self.send(steer, out);
                    }
                    return;
                }
                // After a stop, the CLI's own turn about the stopped jobs ends with a result of
                // its own: with no turn running it is nobody's answer.
                if own && self.stopped && !self.turn.busy && self.waiting.is_none() {
                    self.stopped = false;
                    return;
                }
                // Nothing written is still to come once the turn it was for has ended.
                self.unseen.clear();
                // An interrupted turn ends with is_error: true; it was cancelled, not failed.
                let outcome = match (self.turn.cancelling, failed) {
                    (true, _) => Outcome::Cancelled,
                    (false, true) => Outcome::Failed,
                    (false, false) => Outcome::Done,
                };
                // Done for now, with jobs still running: the turn stays open for them.
                let open = self.turn.busy || self.waiting.is_some();
                if outcome == Outcome::Done && open && !self.background.is_empty() {
                    Usage::merge(&mut self.turn.usage, usage);
                    if self.waiting.replace(text).is_none() {
                        let jobs: Vec<String> =
                            self.background.iter().map(|(_, d)| d.clone()).collect();
                        out.event(Event::Note {
                            text: format!(
                                "turn ended with {} background job(s) running, waiting for them: {}",
                                jobs.len(),
                                jobs.join("; ")
                            ),
                        });
                        out.event(Event::BackgroundWait { jobs });
                    }
                    return;
                }
                self.waiting = None;
                // The task is over (a steer goes on): jobs left running must not run on.
                if outcome != Outcome::Done && self.turn.after.is_none() {
                    self.stop_jobs(out);
                }
                if let Some(next) = self.turn.end(outcome, text, usage, out) {
                    self.user(next, out);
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
        // Waiting for background jobs, the CLI runs no turn: a cancel ends the task now, and a
        // steer or prompt starts the next turn at once.
        if self.waiting.is_some() {
            match cmd {
                Command::Cancel => {
                    let text = self.waiting.take().unwrap_or_default();
                    self.turn.after = None;
                    self.stop_jobs(out);
                    self.turn.end(Outcome::Cancelled, text, None, out);
                    return;
                }
                Command::StopBackground => {
                    let text = self.waiting.take().unwrap_or_default();
                    self.turn.after = None;
                    self.stop_jobs(out);
                    self.turn.end(Outcome::Done, text, None, out);
                    return;
                }
                Command::Prompt(t) | Command::Steer(t) => {
                    self.waiting = None;
                    self.user(t, out);
                    return;
                }
                _ => {}
            }
        }
        match cmd {
            Command::Prompt(t) => self.user(t, out),
            Command::StopBackground | Command::Defer { .. } => {}
            Command::Cancel => {
                self.turn.after = None;
                self.interrupt(out);
            }
            Command::Steer(t) if self.turn.busy => {
                self.turn.after = Some(t);
                self.interrupt(out);
            }
            Command::Steer(t) => self.user(t, out),
            Command::Answer {
                request,
                allow,
                note,
            } => match self.perms.remove(&request) {
                Some(input) if allow => {
                    out.write(json!({ "type": "control_response", "response": {
                    "subtype": "success", "request_id": request,
                    "response": { "behavior": "allow", "updatedInput": input } } }))
                }
                Some(_) => out.write(deny(
                    &request,
                    note.as_deref().unwrap_or("denied by the supervisor"),
                )),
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

    #[test]
    fn uses_the_stdio_permission_tool() {
        let a = Claude::new(&spec(AgentKind::Claude)).args();
        assert!(
            a.windows(2)
                .any(|w| w == ["--permission-prompt-tool", "stdio"]),
            "{a:?}"
        );
        assert!(a.windows(2).any(|w| w == ["--model", "m1"]));
        assert!(!a.iter().any(|x| x == "--dangerously-skip-permissions"));
    }

    #[test]
    fn bypass_skips_permissions_instead_of_the_stdio_tool() {
        let s = Spec {
            bypass: true,
            ..spec(AgentKind::Claude)
        };
        let a = Claude::new(&s).args();
        assert!(
            a.iter().any(|x| x == "--dangerously-skip-permissions"),
            "{a:?}"
        );
        assert!(!a.iter().any(|x| x == "--permission-prompt-tool"), "{a:?}");
        assert!(a.windows(2).any(|w| w == ["--model", "m1"]));
    }

    /// The policy needs all of a long request; only the display copy is cut.
    #[test]
    fn a_long_request_is_cut_for_display_but_kept_whole() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let script = format!("cat > notes.txt <<'EOF'\n{}\nEOF", "x".repeat(3000));
        let (_, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("write".into())),
                Step::Line(
                    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "fleetos-init", "response": {} } }),
                ),
                Step::Line(
                    json!({ "type": "control_request", "request_id": "r1", "request": { "subtype": "can_use_tool",
                "tool_name": "Bash", "input": { "command": script }, "tool_use_id": "t1" } }),
                ),
            ],
        );
        let (detail, full) = events
            .iter()
            .find_map(|e| match e {
                Event::ApprovalNeeded { detail, full, .. } => Some((detail, full)),
                _ => None,
            })
            .expect("approval");
        assert!(detail.chars().count() < 400, "{}", detail.len());
        let v: Value = serde_json::from_str(full).expect("whole json");
        assert_eq!(v["command"], json!(script));
    }

    #[test]
    fn approval_round_trip_and_interrupt() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("touch x".into())),
                Step::Line(
                    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "fleetos-init", "response": {} } }),
                ),
                // Shape from a real run with --permission-prompt-tool stdio.
                Step::Line(
                    json!({ "type": "control_request", "request_id": "r1", "request": { "subtype": "can_use_tool",
                "tool_name": "Bash", "input": { "command": "touch x" }, "tool_use_id": "t1" } }),
                ),
                Step::Cmd(Command::Answer {
                    request: "r1".into(),
                    allow: true,
                    note: None,
                }),
                Step::Line(
                    json!({ "type": "result", "subtype": "success", "is_error": false, "result": "DONE" }),
                ),
                Step::Cmd(Command::Prompt("count".into())),
                Step::Cmd(Command::Cancel),
                Step::Line(
                    json!({ "type": "result", "subtype": "error_during_execution", "is_error": true, "result": "" }),
                ),
            ],
        );
        assert_eq!(
            writes[1]["type"],
            json!("user"),
            "prompt waits for initialize"
        );
        assert!(writes.iter().any(|w| w["response"]["response"]
            == json!({ "behavior": "allow", "updatedInput": { "command": "touch x" } })));
        assert!(
            writes
                .iter()
                .any(|w| w["request"]["subtype"] == json!("interrupt"))
        );
        let ends: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { outcome, .. } => Some(*outcome),
                _ => None,
            })
            .collect();
        assert_eq!(ends, vec![Outcome::Done, Outcome::Cancelled]);
    }

    fn ready() -> Step {
        Step::Line(
            json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "fleetos-init", "response": {} } }),
        )
    }

    /// The echo of a message the CLI has taken up, as a real run sends it.
    fn taken_up(text: &str) -> Step {
        Step::Line(
            json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": text } }),
        )
    }

    /// The end of a turn the CLI started itself, or of one our message was taken into.
    fn own_result(text: &str) -> Step {
        Step::Line(
            json!({ "type": "result", "subtype": "success", "is_error": false, "result": text,
            "origin": { "kind": "task-notification", "producer": "session-task" } }),
        )
    }

    fn result(text: &str) -> Step {
        Step::Line(
            json!({ "type": "result", "subtype": "success", "is_error": false, "result": text }),
        )
    }

    /// The CLI's list of running background jobs, as a real run sends it.
    fn jobs(descriptions: &[&str]) -> Step {
        let tasks: Vec<Value> = descriptions
            .iter()
            .enumerate()
            .map(|(i, d)| json!({ "task_id": format!("b{i}"), "task_type": "local_bash", "description": d }))
            .collect();
        Step::Line(
            json!({ "type": "system", "subtype": "background_tasks_changed", "tasks": tasks }),
        )
    }

    /// A turn that ends with a background job running is not the task's end: the turn the CLI
    /// starts once the job has ended is, with its text.
    #[test]
    fn a_turn_with_a_background_job_running_ends_when_the_job_has() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (_, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("run the e2e test".into())),
                ready(),
                taken_up("run the e2e test"),
                jobs(&["e2e flicker test"]),
                result("The flicker test is running. Next I'll run it against dev."),
            ],
        );
        assert!(ends(&events).is_empty(), "{events:?}");
        assert!(p.is_busy(), "the task goes on while the job runs");
        let note = events.iter().any(|e| {
            matches!(e, Event::Note { text }
            if text.contains("1 background job(s) running") && text.contains("e2e flicker test"))
        });
        assert!(note, "{events:?}");

        // Its end, then the CLI's own turn about it.
        let (_, events) = run(
            &mut p,
            vec![
                jobs(&[]),
                own_result("The flicker test passed against dev."),
            ],
        );
        assert_eq!(
            ends(&events),
            [(Outcome::Done, "The flicker test passed against dev.")]
        );
        assert!(!p.is_busy());
    }

    #[test]
    fn two_jobs_hold_the_turn_until_both_have_ended() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (_, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("go".into())),
                ready(),
                taken_up("go"),
                jobs(&["a", "b"]),
                result("started both"),
                jobs(&["b"]),
                own_result("a is done, b still runs"),
            ],
        );
        assert!(ends(&events).is_empty(), "{events:?}");
        let (_, events) = run(&mut p, vec![jobs(&[]), own_result("both done")]);
        assert_eq!(ends(&events), [(Outcome::Done, "both done")]);
    }

    #[test]
    fn a_cancel_or_a_steer_while_waiting_for_jobs_acts_at_once() {
        let waiting = || {
            vec![
                Step::Cmd(Command::Prompt("go".into())),
                ready(),
                taken_up("go"),
                jobs(&["server"]),
                result("started the server"),
            ]
        };
        let mut p = Claude::new(&spec(AgentKind::Claude));
        run(&mut p, waiting());
        // No turn runs, so nothing would answer an interrupt: the task ends cancelled now.
        let (writes, events) = run(&mut p, vec![Step::Cmd(Command::Cancel)]);
        assert_eq!(ends(&events), [(Outcome::Cancelled, "started the server")]);
        assert!(
            !writes
                .iter()
                .any(|w| w["request"]["subtype"] == json!("interrupt"))
        );

        let mut p = Claude::new(&spec(AgentKind::Claude));
        run(&mut p, waiting());
        let (writes, events) = run(&mut p, vec![Step::Cmd(Command::Steer("stop it".into()))]);
        assert!(ends(&events).is_empty());
        assert_eq!(
            writes.last().expect("write")["message"]["content"],
            json!("stop it")
        );
        // The steer's turn ends the task when no job is left.
        let (_, events) = run(
            &mut p,
            vec![taken_up("stop it"), jobs(&[]), result("stopped")],
        );
        assert_eq!(ends(&events), [(Outcome::Done, "stopped")]);
    }

    fn waiting_on(descriptions: &[&str]) -> Vec<Step> {
        vec![
            Step::Cmd(Command::Prompt("go".into())),
            ready(),
            taken_up("go"),
            jobs(descriptions),
            result("started them"),
        ]
    }

    fn stops(writes: &[Value]) -> Vec<&str> {
        writes
            .iter()
            .filter(|w| w["request"]["subtype"] == json!("stop_task"))
            .filter_map(|w| w["request"]["task_id"].as_str())
            .collect()
    }

    #[test]
    fn stop_background_while_waiting_stops_each_job_and_ends_done() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        run(&mut p, waiting_on(&["a", "b"]));
        let (writes, events) = run(&mut p, vec![Step::Cmd(Command::StopBackground)]);
        assert_eq!(stops(&writes), ["b0", "b1"]);
        let ids: Vec<&str> = writes
            .iter()
            .filter_map(|w| w["request_id"].as_str())
            .filter(|id| id.starts_with("fleetos-stop-"))
            .collect();
        assert_eq!(ids, ["fleetos-stop-1", "fleetos-stop-2"]);
        assert_eq!(ends(&events), [(Outcome::Done, "started them")]);
        assert!(
            events.iter().any(|e| matches!(e, Event::Note { text }
            if text.contains("stopped 2 background job(s): a; b"))),
            "{events:?}"
        );
        assert!(!p.is_busy());
        // Nothing waits any more: a second stop does nothing.
        let (writes, events) = run(&mut p, vec![Step::Cmd(Command::StopBackground)]);
        assert!(stops(&writes).is_empty() && events.is_empty(), "{events:?}");
    }

    #[test]
    fn stop_background_with_no_wait_is_a_no_op() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("go".into())),
                ready(),
                taken_up("go"),
                jobs(&["a"]),
                Step::Cmd(Command::StopBackground),
            ],
        );
        assert!(stops(&writes).is_empty());
        assert!(ends(&events).is_empty());
        assert!(p.is_busy());
    }

    #[test]
    fn the_background_wait_is_announced_once() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (_, events) = run(&mut p, waiting_on(&["a", "b"]));
        let (_, more) = run(&mut p, vec![jobs(&["b"]), own_result("a done")]);
        let waits: Vec<&Vec<String>> = events
            .iter()
            .chain(more.iter())
            .filter_map(|e| match e {
                Event::BackgroundWait { jobs } => Some(jobs),
                _ => None,
            })
            .collect();
        assert_eq!(waits, [&vec!["a".to_owned(), "b".to_owned()]]);
    }

    #[test]
    fn a_cancel_while_waiting_stops_the_jobs() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        run(&mut p, waiting_on(&["server"]));
        let (writes, events) = run(&mut p, vec![Step::Cmd(Command::Cancel)]);
        assert_eq!(stops(&writes), ["b0"]);
        assert_eq!(ends(&events), [(Outcome::Cancelled, "started them")]);
    }

    #[test]
    fn a_cancelled_result_stops_listed_jobs_and_a_done_one_does_not() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("go".into())),
                ready(),
                taken_up("go"),
                jobs(&["server"]),
                Step::Cmd(Command::Cancel),
                Step::Line(json!({ "type": "result", "is_error": true, "result": "" })),
            ],
        );
        assert_eq!(stops(&writes), ["b0"]);
        assert_eq!(ends(&events), [(Outcome::Cancelled, "")]);

        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, _) = run(&mut p, waiting_on(&["server"]));
        assert!(stops(&writes).is_empty());
        // A failed turn ends the task too.
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("go".into())),
                ready(),
                taken_up("go"),
                jobs(&["server"]),
                Step::Line(json!({ "type": "result", "is_error": true, "result": "boom" })),
            ],
        );
        assert_eq!(stops(&writes), ["b0"]);
        assert_eq!(ends(&events), [(Outcome::Failed, "boom")]);
    }

    /// After a stop the CLI may still send an empty job list and a result of its own. Without a
    /// turn running, `Turn::end` would report it as another `TurnEnded`; it is dropped instead,
    /// and a later task is answered by its own result only.
    #[test]
    fn the_clis_late_own_result_after_a_stop_ends_nothing() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        run(&mut p, waiting_on(&["a"]));
        run(&mut p, vec![Step::Cmd(Command::StopBackground)]);
        let (_, events) = run(&mut p, vec![jobs(&[]), own_result("a was stopped")]);
        assert!(ends(&events).is_empty(), "{events:?}");
        assert!(!p.is_busy());
        let (_, events) = run(
            &mut p,
            vec![
                Step::Cmd(Command::Prompt("next".into())),
                taken_up("next"),
                result("next done"),
            ],
        );
        assert_eq!(ends(&events), [(Outcome::Done, "next done")]);
    }

    fn ends(events: &[Event]) -> Vec<(Outcome, &str)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { outcome, text, .. } => Some((*outcome, text.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Both orders seen in real runs.
    #[test]
    fn the_end_of_the_clis_own_turn_does_not_end_a_prompt_it_has_not_taken_up() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let prompt = || Step::Cmd(Command::Prompt("next".into()));
        // Run after the CLI's own turn.
        let (_, events) = run(
            &mut p,
            vec![
                ready(),
                prompt(),
                own_result("a poem"),
                taken_up("next"),
                result("SECOND"),
            ],
        );
        assert_eq!(ends(&events), [(Outcome::Done, "SECOND")]);
        // Taken into it: its one result is the answer.
        let (_, events) = run(&mut p, vec![prompt(), taken_up("next"), own_result("both")]);
        assert_eq!(ends(&events), [(Outcome::Done, "both")]);
    }

    #[test]
    fn a_cancel_or_steer_that_hits_the_clis_own_turn_still_reaches_the_prompt() {
        let interrupts = |writes: &[Value]| {
            let sent = writes
                .iter()
                .filter(|w| w["request"]["subtype"] == json!("interrupt"));
            sent.count()
        };
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, events) = run(
            &mut p,
            vec![
                ready(),
                Step::Cmd(Command::Prompt("next".into())),
                Step::Cmd(Command::Cancel),
                own_result(""),
                taken_up("next"),
                result(""),
            ],
        );
        assert_eq!(interrupts(&writes), 2, "{writes:?}");
        assert_eq!(ends(&events), [(Outcome::Cancelled, "")]);

        let mut p = Claude::new(&spec(AgentKind::Claude));
        let (writes, events) = run(
            &mut p,
            vec![
                ready(),
                Step::Cmd(Command::Prompt("next".into())),
                Step::Cmd(Command::Steer("faster".into())),
                own_result(""),
                taken_up("next"),
                taken_up("faster"),
                result("done"),
            ],
        );
        assert_eq!(interrupts(&writes), 1, "{writes:?}");
        let said: Vec<_> = writes
            .iter()
            .filter(|w| w["type"] == json!("user"))
            .map(|w| w["message"]["content"].clone())
            .collect();
        assert_eq!(said, [json!("next"), json!("faster")]);
        assert_eq!(ends(&events), [(Outcome::Done, "done")]);
    }

    #[test]
    fn the_model_comes_from_the_captured_init_line() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let line = captured(include_str!("../tests/fixtures/claude-model.jsonl")).remove(0);
        let (_, events) = run(&mut p, vec![Step::Line(line)]);
        assert!(events.contains(&Event::Ready {
            session: Some("9e0755f6-7b89-423a-81db-12ca7fc15651".into()),
            model: Some("claude-haiku-5-5".into()),
        }));
    }

    #[test]
    fn usage_from_captured_result_lines_with_the_cost_of_each_turn() {
        let mut p = Claude::new(&spec(AgentKind::Claude));
        let mut steps = vec![Step::Line(
            json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "fleetos-init", "response": {} } }),
        )];
        for line in captured(include_str!("../tests/fixtures/claude-usage.jsonl")) {
            steps.extend([Step::Cmd(Command::Prompt("p".into())), Step::Line(line)]);
        }
        let got = usages(&run(&mut p, steps).1);
        // The second line reports total_cost_usd 0.01144701 for the session.
        let second = 0.01144701 - 0.01016265;
        assert_eq!(
            got,
            [
                Some(usage(4, 116, 115_054, Some(0.01016265))),
                Some(usage(2, 5, 63_262, Some(second))),
            ]
        );
    }
}
