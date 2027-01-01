//! One task's work as a person reads it: what it was asked, what it is doing now, what it
//! produced, and the steps it took, in plain verbs (DESIGN.md section 16.31). The console's work
//! view and the web console's both draw it, from the daemon's `result` and `watch`.

use fleetos_daemon::{Client, Subject, subject};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

use crate::events::{Color, call_text, one_line};

/// Events `watch` gives per call; fewer means there are no more.
const PAGE: usize = 200;

/// One step of the work: when, a verb, what it acted on, and how it was let through.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub at: String,
    pub verb: &'static str,
    pub text: String,
    /// "you allowed", "denied: nobody to answer", ...
    pub note: Option<String>,
    pub color: Color,
    tool: Option<String>,
}

/// A task's work, read from its row and its events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Work {
    pub task: String,
    pub worker: String,
    pub model: String,
    pub state: String,
    pub prompt: String,
    /// While it runs: the step it is on, or what it waits for.
    pub doing: Option<String>,
    pub result: String,
    /// The last thing it said between its steps, whole.
    pub said: String,
    pub check: Option<(bool, String)>,
    pub tokens: u64,
    pub took_s: Option<i64>,
    pub steps: Vec<Step>,
    /// Files it wrote or edited, each once, in the order first touched.
    pub files: Vec<String>,
    /// The same files as the agent named them.
    pub paths: Vec<String>,
}

/// Read task `task`'s row and every event of it.
pub async fn load(client: &Client, task: &str) -> Result<(Value, Vec<Value>), String> {
    let row = client
        .call("result", json!({ "task": task }))
        .await
        .map_err(|e| e.to_string())?;
    let mut events = Vec::new();
    let mut since = 0u64;
    loop {
        let got = client
            .call("watch", json!({ "task": task, "since": since, "timeout_s": 0 }))
            .await
            .map_err(|e| e.to_string())?;
        let page = got["events"].as_array().cloned().unwrap_or_default();
        let n = page.len();
        events.extend(page);
        match got["cursor"].as_u64() {
            Some(c) if n >= PAGE && c > since => since = c,
            _ => break,
        }
    }
    Ok((row, events))
}

fn clock(event: &Value, zone: UtcOffset) -> String {
    event["at"]
        .as_str()
        .and_then(|a| OffsetDateTime::parse(a, &Rfc3339).ok())
        .map(|t| {
            let t = t.to_offset(zone);
            format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
        })
        .unwrap_or_else(|| "--:--:--".into())
}

/// The verb a tool call is said with.
pub(crate) fn verb(tool: &str) -> &'static str {
    match tool {
        "Bash" | "shell" | "exec_command" | "local_shell" | "run_shell_command" | "bash" => "ran",
        "Write" | "write" | "write_file" | "create_file" => "wrote",
        "Edit" | "MultiEdit" | "edit" | "apply_patch" | "replace" | "NotebookEdit" => "edited",
        "Read" | "read" | "read_file" | "view" => "read",
        "Grep" | "Glob" | "grep" | "glob" | "search" | "find" | "list_directory" | "LS" => "searched",
        "WebFetch" | "WebSearch" | "web_fetch" | "web_search" => "web",
        "Task" | "Agent" => "agent",
        _ => "used",
    }
}

impl Work {
    /// The work of task row `row` from its `events`, times in `zone`.
    pub fn from(row: &Value, events: &[Value], zone: UtcOffset) -> Work {
        let field = |key: &str| row[key].as_str().unwrap_or("").to_owned();
        let mut w = Work {
            task: field("id"),
            worker: field("worker"),
            state: field("state"),
            result: field("result"),
            ..Work::default()
        };
        w.tokens = ["input_tokens", "output_tokens", "cached_tokens"]
            .iter()
            .filter_map(|k| row["usage"][k].as_u64())
            .sum();
        let finished = !matches!(
            w.state.as_str(),
            "queued" | "running" | "awaiting_approval" | "checking"
        );
        let at = |k: &str| row[k].as_str().and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok());
        if finished && let (Some(a), Some(b)) = (at("created_at"), at("updated_at")) {
            w.took_s = Some((b - a).whole_seconds().max(0));
        }
        let mut waiting = None;
        for e in events {
            let kind = e["kind"].as_str().unwrap_or("");
            let data = &e["data"];
            let text = |k: &str| data[k].as_str().unwrap_or("");
            if let Some(m) = e["model"].as_str().filter(|m| !m.is_empty()) {
                w.model = crate::events::model_name(Some(m));
            }
            let step = |verb: &'static str, body: String, color: Color| Step {
                at: clock(e, zone),
                verb,
                text: one_line(&body),
                note: None,
                color,
                tool: None,
            };
            match kind {
                "dispatched" => w.prompt = text("prompt").trim().to_owned(),
                "scheduled" => {
                    let why = format!("{}: {}", text("schedule"), text("why"));
                    w.steps.push(step("schedule", why, Color::Dim));
                }
                "tool" => {
                    let tool = text("name").to_owned();
                    let cwd = if data["cwd"].is_string() { &data["cwd"] } else { &row["cwd"] };
                    let call = json!({ "tool": tool, "detail": text("detail"), "cwd": cwd });
                    if let Subject::Paths(paths) = subject(&tool, text("detail"))
                        && matches!(verb(&tool), "wrote" | "edited")
                    {
                        for p in paths {
                            if !w.paths.contains(&p) {
                                w.paths.push(p.clone());
                            }
                            let shown = call_text(&json!({ "tool": tool, "detail": format!("{{\"file_path\":{}}}", json!(p)), "cwd": cwd }));
                            if !w.files.contains(&shown) {
                                w.files.push(shown);
                            }
                        }
                    }
                    let said = call_text(&call);
                    let body = match verb(&tool) {
                        "used" | "web" | "agent" if !said.starts_with(&tool) => format!("{tool} {said}"),
                        _ => said,
                    };
                    let mut s = step(verb(&tool), body, Color::Plain);
                    s.tool = Some(tool);
                    w.steps.push(s);
                    waiting = None;
                }
                "said" => {
                    let first = text("text").trim().lines().next().unwrap_or("").to_owned();
                    if !first.is_empty() {
                        w.said = text("text").trim().to_owned();
                        w.steps.push(step("said", first, Color::Dim));
                    }
                }
                "approval_needed" => {
                    waiting = Some(call_text(data));
                    w.note_tool(data, "asked you", Color::Amber);
                }
                "approval_answered" => {
                    waiting = None;
                    let by = match text("by") {
                        "human" | "" => "you".to_owned(),
                        by => by.to_owned(),
                    };
                    let (note, color) = match data["allow"].as_bool() {
                        Some(true) => (format!("{by} allowed"), Color::Green),
                        Some(false) => (format!("{by} denied"), Color::Amber),
                        None => ("answered in the terminal".to_owned(), Color::Green),
                    };
                    w.note_tool(data, &note, color);
                }
                "approval_blocked" => w.note_tool(data, "denied: nobody to answer", Color::Amber),
                "steered" => {
                    let first = text("text").trim().lines().next().unwrap_or("").to_owned();
                    w.steps.push(step("steered", first, Color::Amber));
                }
                "stalled" => w.steps.push(step("stalled", text("note").to_owned(), Color::Amber)),
                "check" => {
                    let passed = data["passed"] == json!(true);
                    let output = text("output").trim().to_owned();
                    let last = output.lines().last().unwrap_or("").to_owned();
                    let (verb, color) = if passed {
                        ("check ok", Color::Green)
                    } else {
                        ("check failed", Color::Red)
                    };
                    w.steps.push(step(verb, last, color));
                    w.check = Some((passed, output));
                }
                "turn_ended" => {
                    let (verb, color) = match text("outcome") {
                        "done" => ("done", Color::Green),
                        "cancelled" => ("cancelled", Color::Amber),
                        _ => ("failed", Color::Red),
                    };
                    w.steps.push(step(verb, String::new(), color));
                }
                "exited" => w.steps.push(step("exited", text("stderr").trim().lines().last().unwrap_or("").to_owned(), Color::Red)),
                _ => {}
            }
        }
        if !finished {
            w.doing = Some(match (&waiting, w.state.as_str()) {
                (Some(call), _) => format!("waiting on you: {call}"),
                (None, "awaiting_approval") => "waiting on you".to_owned(),
                (_, "checking") => "checking".to_owned(),
                (_, "queued") => "queued: waits for the worker's turn".to_owned(),
                _ => match w.steps.iter().rev().find(|s| s.tool.is_some()) {
                    Some(s) => format!("{} {}", s.verb, s.text),
                    None => "starting".to_owned(),
                },
            });
        }
        w
    }

    /// Put `note` on the latest step that called the tool `data` names: an approval comes after
    /// the call it is about.
    fn note_tool(&mut self, data: &Value, note: &str, color: Color) {
        let tool = data["tool"].as_str().unwrap_or("");
        if let Some(s) = self
            .steps
            .iter_mut()
            .rev()
            .find(|s| s.tool.as_deref() == Some(tool))
        {
            s.note = Some(note.to_owned());
            if color != Color::Green {
                s.color = color;
            }
        }
    }

    /// The first line: worker, model, state and numbers.
    pub fn headline(&self) -> String {
        let mut parts = vec![self.worker.clone()];
        if !self.model.is_empty() {
            parts.push(self.model.clone());
        }
        parts.push(match self.took_s {
            Some(t) => format!("{} in {}", self.state, seconds(t)),
            None => self.state.clone(),
        });
        match &self.check {
            Some((true, _)) => parts.push("check passed".into()),
            Some((false, _)) => parts.push("check failed".into()),
            None => {}
        }
        if self.tokens > 0 {
            parts.push(format!("{} tokens", crate::top::view::tokens(self.tokens)));
        }
        parts.join(" · ")
    }

    /// The work for the web console.
    pub fn json(&self) -> Value {
        let steps: Vec<Value> = self
            .steps
            .iter()
            .map(|s| {
                json!({ "at": s.at, "verb": s.verb, "text": s.text, "note": s.note,
                        "color": crate::web::color_name(s.color) })
            })
            .collect();
        json!({
            "task": self.task, "headline": self.headline(), "worker": self.worker,
            "state": self.state, "prompt": self.prompt, "doing": self.doing,
            "result": self.result, "said": self.said, "tokens": self.tokens, "took": self.took_s,
            "check": self.check.as_ref().map(|(passed, output)| json!({ "passed": passed, "output": output })),
            "steps": steps, "files": self.files,
        })
    }

    /// The work as the terminal console draws it, `width` columns wide, with color.
    pub fn lines(&self, width: usize) -> Vec<String> {
        let fit = |s: &str| crate::top::view::fit(s, width);
        // Lines under an 8-column label.
        let fit_in = |s: &str| crate::top::view::fit(s, width.saturating_sub(8));
        let label = |l: &str| format!("\x1b[2m{l:<8}\x1b[0m");
        let mut out = vec![format!("\x1b[1m{}\x1b[0m", fit(&self.headline())), String::new()];
        let block = |name: &str, text: &str, out: &mut Vec<String>| {
            for (i, line) in text.lines().enumerate() {
                let head = if i == 0 { label(name) } else { " ".repeat(8) };
                out.push(format!("{head}{}", fit_in(line)));
            }
        };
        block("TASK", self.prompt.trim(), &mut out);
        if let Some(doing) = &self.doing {
            out.push(format!("{}\x1b[33m{}\x1b[0m", label("DOING"), fit_in(doing)));
        }
        if !self.result.trim().is_empty() {
            out.push(String::new());
            block("RESULT", self.result.trim(), &mut out);
        }
        if let Some((passed, output)) = &self.check
            && !passed
        {
            out.push(String::new());
            block("CHECK", output.trim(), &mut out);
        }
        if !self.files.is_empty() {
            out.push(String::new());
            out.push(format!("{}{}", label("FILES"), fit_in(&self.files.join(", "))));
        }
        out.push(String::new());
        for (i, s) in self.steps.iter().enumerate() {
            let head = if i == 0 { label("STEPS") } else { " ".repeat(8) };
            let note = s.note.as_deref().map(|n| format!("  ({n})")).unwrap_or_default();
            let body = format!("{}  {:<12} {}{note}", s.at, s.verb, s.text);
            out.push(format!("{head}{}", s.color.paint(&fit_in(&body), true)));
        }
        if self.steps.is_empty() {
            out.push(format!("{}\x1b[2mnothing yet\x1b[0m", label("STEPS")));
        }
        out
    }
}

fn seconds(t: i64) -> String {
    if t < 60 {
        format!("{t}s")
    } else {
        format!("{}m{:02}s", t / 60, t % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, at: &str, data: Value) -> Value {
        json!({ "kind": kind, "at": format!("2026-12-09T10:{at}Z"), "data": data,
                "model": "claude-sonnet-5-5", "worker": "claude.todo-app" })
    }

    #[test]
    fn a_task_reads_as_what_it_was_asked_did_and_produced() {
        let row = json!({ "id": "t1", "worker": "claude.todo-app", "state": "done",
            "result": "todo.py and test_todo.py are created.\n- 7 tests pass.",
            "usage": { "input_tokens": 1000, "output_tokens": 500 },
            "created_at": "2026-12-09T10:29:10Z", "updated_at": "2026-12-09T10:29:50Z" });
        let events = vec![
            ev("dispatched", "29:10", json!({ "prompt": "Create todo.py" })),
            ev("ready", "29:10", json!({})),
            ev("tool", "29:12", json!({ "name": "Bash", "detail": "{\"command\":\"pwd && ls -a\"}" })),
            ev("tool", "29:18", json!({ "name": "Write", "detail": "{\"file_path\":\"/p/todo.py\",\"content\":\"x\"}", "cwd": "/p" })),
            ev("approval_needed", "29:18", json!({ "tool": "Write", "detail": "todo.py" })),
            ev("approval_answered", "29:25", json!({ "tool": "Write", "allow": true, "by": "human" })),
            ev("tool", "29:23", json!({ "name": "WebFetch", "detail": "{\"url\":\"https://x\"}" })),
            ev("approval_blocked", "29:24", json!({ "tool": "WebFetch", "detail": "https://x" })),
            ev("check", "29:50", json!({ "passed": true, "output": "Ran 7 tests\nOK" })),
            ev("turn_ended", "29:50", json!({ "outcome": "done", "text": "todo.py ..." })),
        ];
        let w = Work::from(&row, &events, UtcOffset::UTC);
        assert_eq!(w.prompt, "Create todo.py");
        assert_eq!(w.model, "claude-sonnet-5-5");
        assert_eq!(w.took_s, Some(40));
        assert_eq!(w.doing, None, "a finished task does nothing now");
        assert_eq!(w.files, vec!["todo.py".to_owned()]);
        let said: Vec<String> = w
            .steps
            .iter()
            .map(|s| format!("{} {} {}", s.verb, s.text, s.note.as_deref().unwrap_or("")).trim().to_owned())
            .collect();
        assert_eq!(said[0], "ran pwd && ls -a");
        assert_eq!(said[1], "wrote todo.py you allowed");
        assert!(said[2].starts_with("web WebFetch") && said[2].ends_with("denied: nobody to answer"), "{said:?}");
        assert_eq!(said[3], "check ok OK");
        assert_eq!(said[4], "done");
        assert_eq!(said.len(), 5, "ready and the like are left out: {said:?}");
        assert_eq!(w.headline(), "claude.todo-app · claude-sonnet-5-5 · done in 40s · check passed · 1.5k tokens");
        let text = w.lines(100).join("\n");
        assert!(text.contains("RESULT") && text.contains("- 7 tests pass."), "{text}");
    }

    #[test]
    fn a_running_task_says_what_it_does_now_or_waits_for() {
        let row = json!({ "id": "t2", "worker": "w", "state": "running" });
        let mut events = vec![ev("tool", "00:01", json!({ "name": "Bash", "detail": "{\"command\":\"cargo test\"}" }))];
        let w = Work::from(&row, &events, UtcOffset::UTC);
        assert_eq!(w.doing.as_deref(), Some("ran cargo test"));
        events.push(ev("approval_needed", "00:02", json!({ "tool": "Bash", "detail": "{\"command\":\"rm -rf target\"}" })));
        let row = json!({ "id": "t2", "worker": "w", "state": "awaiting_approval" });
        let w = Work::from(&row, &events, UtcOffset::UTC);
        assert_eq!(w.doing.as_deref(), Some("waiting on you: rm -rf target"));
    }

    #[test]
    fn paths_show_from_the_workers_directory() {
        let row = json!({ "id": "t3", "worker": "w", "state": "done", "cwd": "/p" });
        let events = vec![ev("tool", "00:01", json!({ "name": "Write",
            "detail": "{\"file_path\":\"/p/notes/a.md\",\"content\":\"x\"}" }))];
        let w = Work::from(&row, &events, UtcOffset::UTC);
        assert_eq!(w.files, ["notes/a.md"]);
        assert_eq!(w.steps[0].text, "notes/a.md");
    }
}
