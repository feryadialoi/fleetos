//! The conversation with one agent as the page draws it (specs/conversation.md): what it was
//! told, what it said, each tool call with what came of it, and how each turn ended. Made from
//! the daemon's `talk`. Everything here is read from the events; nothing is guessed.

use std::collections::HashMap;

use fleetos_daemon::{Subject, subject};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::board::{reason, who};
use crate::events::relative;
use crate::work::verb;

/// The most files of a search that are listed.
const FOUND: usize = 40;

/// What the page gets: the items, oldest first, and the event from which to ask again to have
/// what is new and what has changed since.
pub fn talk(events: &[Value], more: bool, cwd: Option<&str>) -> Value {
    let mut t = Talk { cwd, ..Talk::default() };
    for e in events {
        t.take(e);
    }
    let last = events.last().and_then(|e| e["seq"].as_i64()).unwrap_or(0);
    // A call that still runs changes when it ends, so it is read again until then.
    let from = t.open.values().filter_map(|i| t.items[*i]["id"].as_i64()).min().unwrap_or(last + 1);
    json!({ "items": t.items, "more": more, "from": if events.is_empty() { Value::Null } else { json!(from) } })
}

#[derive(Default)]
struct Talk<'a> {
    cwd: Option<&'a str>,
    items: Vec<Value>,
    /// The calls that have not ended, by the CLI's id, as places in `items`.
    open: HashMap<String, usize>,
    /// Its last words, which the end of its turn gives again.
    said: String,
}

impl Talk<'_> {
    fn add(&mut self, e: &Value, what: &str, value: Value) {
        let at = e["at"].as_str().and_then(|a| OffsetDateTime::parse(a, &Rfc3339).ok());
        let at = at.map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64);
        self.items.push(json!({ "id": e["seq"], "at": at, "task": e["task"], what: value }));
    }

    fn note(&mut self, e: &Value, text: impl Into<String>) {
        self.add(e, "note", json!({ "text": text.into() }));
    }

    fn take(&mut self, e: &Value) {
        let data = &e["data"];
        let text = |k: &str| data[k].as_str().unwrap_or("").trim();
        match e["kind"].as_str().unwrap_or("") {
            "dispatched" => {
                let told = json!({ "by": text("by"), "text": text("prompt"), "files": data["files"] });
                self.add(e, "told", told);
            }
            "steered" => self.add(e, "told", json!({ "by": text("by"), "text": text("text"), "files": data["files"] })),
            "mail_delivered" if text("how") == "steer" => {
                let from: Vec<&str> = data["from"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                self.add(e, "told", json!({ "by": from.join(", "), "text": text("text") }));
            }
            "said" => {
                let words = text("text").to_owned();
                if !words.is_empty() {
                    self.add(e, "said", json!({ "text": words, "before": data["before"] }));
                    self.said = words;
                }
            }
            "tool" => {
                let mut call = call(data, self.cwd);
                call["call"] = data["call"].clone();
                self.add(e, "call", call);
                // A call with no id cannot be told from another: it stands without an end.
                match data["call"].as_str().filter(|c| !c.is_empty()) {
                    Some(id) => drop(self.open.insert(id.to_owned(), self.items.len() - 1)),
                    None => self.items.last_mut().expect("just added")["call"]["state"] = json!("unknown"),
                }
            }
            "tool_end" => {
                if let Some(i) = self.open.remove(text("call")) {
                    end(&mut self.items[i]["call"], data);
                }
            }
            "approval_needed" => self.of_tool(data, json!({ "asks": true })),
            "approval_answered" => {
                let by = match text("by") {
                    "" | "human" => "You",
                    by => by,
                };
                let allowed = data["allow"].as_bool();
                let how = match allowed {
                    Some(true) => format!("{by} allowed it"),
                    Some(false) => format!("{by} did not allow it"),
                    None => "Answered in its terminal".to_owned(),
                };
                self.of_tool(data, json!({ "how": how }));
                // What the person said with the answer is theirs; the rule that held it is not.
                let said = text("note").split("\nHeld for an answer (").next().unwrap_or("").trim();
                if !said.is_empty() && !said.starts_with("Held for an answer (") {
                    self.add(e, "told", json!({ "by": text("by"), "text": said }));
                }
            }
            "approval_blocked" => self.of_tool(data, json!({ "how": "Not allowed: nobody was there to ask" })),
            "check" => self.add(e, "check", json!({ "passed": data["passed"] == json!(true), "text": text("output") })),
            "turn_ended" => self.turn_ended(e, text("outcome"), text("text")),
            "model_changed" => {
                let kind = e["worker"].as_str().and_then(|w| w.split('.').next()).unwrap_or("");
                self.note(e, format!("From here on it runs {}", who(kind, text("model"))));
            }
            // `gone`: from that message up to here it knows nothing any more; `undid`: again it does.
            "went_back" => self.add(e, "note", json!({ "text": text("text"), "gone": data["from"], "undid": data["undid"] })),
            "stalled" => self.note(e, text("note")),
            "retrying" => self.note(e, format!("It is tried again: {}", text("error"))),
            "scheduled" => self.note(e, format!("Started by {}: {}", text("schedule"), text("why"))),
            "exited" => {
                self.close();
                self.note(e, "Its program ended");
            }
            "page" => self.add(e, "page", data.clone()),
            _ => {}
        }
    }

    /// Put `more` on the latest open call of the tool `data` names: a request comes after it.
    fn of_tool(&mut self, data: &Value, more: Value) {
        let same = |i: &&usize| self.items[**i]["call"]["tool"] == data["tool"];
        let Some(i) = self.open.values().filter(same).max().copied() else { return };
        let call = &mut self.items[i]["call"];
        call["asks"] = json!(false);
        for (k, v) in more.as_object().into_iter().flatten() {
            call[k] = v.clone();
        }
    }

    fn turn_ended(&mut self, e: &Value, outcome: &str, last: &str) {
        self.close();
        let state = match outcome {
            "done" | "cancelled" => outcome,
            _ => "failed",
        };
        // The end repeats its last words.
        let said = (last != self.said && !last.is_empty()).then(|| match last {
            "fleetosd restarted" => reason(last),
            _ => last.to_owned(),
        });
        self.add(e, "end", json!({ "state": state, "text": said }));
        self.said.clear();
    }

    /// The turn is over: a call whose end was never told has none.
    fn close(&mut self) {
        for (_, i) in self.open.drain() {
            self.items[i]["call"]["state"] = json!("unknown");
            self.items[i]["call"]["asks"] = json!(false);
        }
    }
}

/// What kind of work a call is, for how it is drawn.
pub fn kind_of(tool: &str, detail: &str) -> &'static str {
    let bare = tool.rsplit("__").next().unwrap_or(tool).to_ascii_lowercase();
    if bare == "run_code" {
        return "code";
    }
    match verb(tool) {
        "ran" => return "run",
        "wrote" | "edited" => return "edit",
        "read" => return "read",
        "searched" => return "find",
        "web" => return "web",
        _ => {}
    }
    // A list of things to do is no file.
    if tool.starts_with("mcp__") || bare.contains("todo") {
        return "other";
    }
    let has = |words: &[&str]| words.iter().any(|w| bare.contains(w));
    if has(&["edit", "write", "patch", "replace", "create_file", "filechange"]) {
        "edit"
    } else if has(&["read", "view_file", "open_file"]) {
        "read"
    } else if has(&["grep", "search", "find", "glob", "list"]) && !has(&["web"]) {
        "find"
    } else if has(&["web", "fetch", "browse"]) {
        "web"
    } else if matches!(subject(tool, detail), Subject::Command(_)) {
        "run"
    } else {
        "other"
    }
}

/// A call that begins, from its event.
fn call(data: &Value, cwd: Option<&str>) -> Value {
    let tool = data["name"].as_str().unwrap_or("");
    let detail = data["detail"].as_str().unwrap_or("");
    // The whole input when the feed's was cut.
    let whole = data["full"].as_str().unwrap_or(detail);
    let input: Value = serde_json::from_str(whole).unwrap_or(Value::Null);
    let field = |keys: &[&str]| keys.iter().find_map(|k| input[*k].as_str()).map(str::to_owned);
    let kind = kind_of(tool, whole);
    let mut c = json!({ "kind": kind, "tool": tool, "state": "running" });
    let said = field(&["description", "title"]);
    match subject(tool, whole) {
        Subject::Command(command) => {
            c["title"] = json!(said.unwrap_or_else(|| first_line(&command)));
            c["command"] = json!(command);
        }
        Subject::Paths(paths) => {
            let shown: Vec<&str> = paths.iter().map(|p| relative(p, cwd)).collect();
            c["title"] = json!(shown.join(", "));
            c["path"] = json!(shown.join(", "));
        }
        Subject::Other => {
            let words = match kind {
                "find" => field(&["pattern", "query", "Query", "regex", "glob"]),
                "web" => field(&["url", "Url", "query", "Query"]),
                _ => said,
            };
            c["title"] = json!(words.unwrap_or_else(|| named(tool)));
            if kind != "code" {
                c["input"] = json!(if input.is_object() { serde_json::to_string_pretty(&input).unwrap_or_default() } else { whole.to_owned() });
            }
        }
    }
    if kind == "find"
        && let Some(what) = field(&["pattern", "query", "Query", "regex"])
    {
        c["title"] = json!(what);
    }
    if kind == "code" {
        c["title"] = json!(named(tool));
        c["command"] = json!(field(&["code", "script"]).unwrap_or_else(|| whole.to_owned()));
    }
    if kind == "read"
        && let Some(n) = input["limit"].as_u64()
    {
        let first = input["offset"].as_u64().unwrap_or(1).max(1);
        c["lines"] = json!([first, first + n.saturating_sub(1)]);
    }
    c
}

/// A tool's name for a person: `mcp__gateos__run_code` is "gateos: run code".
fn named(tool: &str) -> String {
    match tool.strip_prefix("mcp__").and_then(|t| t.split_once("__")) {
        Some((server, name)) => format!("{}: {}", server.replace('_', " "), name.replace('_', " ")),
        None => tool.replace('_', " "),
    }
}

fn first_line(text: &str) -> String {
    text.trim().lines().next().unwrap_or("").to_owned()
}

/// The end of a call, from its event.
fn end(call: &mut Value, data: &Value) {
    let text = data["text"].as_str().unwrap_or("");
    let whole = data["left_out"].as_u64().unwrap_or(0) == 0;
    call["asks"] = json!(false);
    call["state"] = json!(match data["ok"].as_bool() {
        Some(true) => "ok",
        Some(false) => "failed",
        None => "unknown",
    });
    for k in ["took_ms", "left_out", "size", "diff"] {
        call[k] = data[k].clone();
    }
    // What only the person gets is forgotten after a while; then there is none to show.
    call["text"] = data["text"].clone();
    match call["kind"].as_str().unwrap_or("") {
        "run" => call["tests"] = json!(tests(text, whole)),
        "find" => call["found"] = found(text),
        "code" => {
            // GateOS says how many calls its script made, not which.
            let inner = serde_json::from_str::<Value>(text).ok().and_then(|v| v["tool_calls"].as_u64());
            call["inner"] = json!(inner);
        }
        _ => {}
    }
}

/// How many tests passed and failed, where the output says so (R-010). `whole` is false when
/// its middle is left out: then only a summary in one line can be read.
fn tests(out: &str, whole: bool) -> Option<Value> {
    let said = |of: &str, passed: u64, failed: u64| Some(json!({ "passed": passed, "failed": failed, "of": of }));
    // pytest, and Jest or Vitest: the last line that sums them up.
    for line in out.lines().rev() {
        let l = line.trim();
        let sums = (l.starts_with("==") && l.contains(" in ")) || l.starts_with("Tests:") || l.starts_with("Tests  ");
        if sums && (l.contains("passed") || l.contains("failed")) {
            return said("test", before(l, "passed").unwrap_or(0), before(l, "failed").unwrap_or(0));
        }
    }
    // node --test and other TAP with a summary.
    let after = |word: &str| out.lines().rev().find_map(|l| l.trim().strip_prefix(word)?.trim().parse::<u64>().ok());
    if let (Some(p), Some(f)) = (after("# pass "), after("# fail ")) {
        return said("test", p, f);
    }
    if !whole {
        return None;
    }
    let mut sum = (0, 0, false);
    for l in out.lines().filter(|l| l.trim_start().starts_with("test result: ")) {
        sum = (sum.0 + before(l, "passed").unwrap_or(0), sum.1 + before(l, "failed").unwrap_or(0), true);
    }
    if sum.2 {
        return said("test", sum.0, sum.1);
    }
    let lines = |starts: &[&str]| out.lines().filter(|l| starts.iter().any(|s| l.trim_start().starts_with(s))).count() as u64;
    let (p, f) = (lines(&["--- PASS: "]), lines(&["--- FAIL: "]));
    if p > 0 {
        return said("test", p, f);
    }
    // `go test` without -v names only what failed, so its packages are counted.
    let (p, f) = (lines(&["ok  \t"]), lines(&["FAIL\t"]));
    if p + f > 0 {
        return said("package", p, f);
    }
    let tap = |word: &str| {
        let numbered = |l: &str| l.strip_prefix(word).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
        out.lines().filter(|l| numbered(l)).count() as u64
    };
    let (p, f) = (tap("ok "), tap("not ok "));
    if p + f > 0 && out.lines().any(|l| l.starts_with("TAP version") || l.starts_with("1..")) {
        return said("test", p, f);
    }
    None
}

/// The number right before `word` in `line`: 12 in `3 failed, 12 passed`.
fn before(line: &str, word: &str) -> Option<u64> {
    let mut last = None;
    for w in line.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()) {
        if w == word {
            return last;
        }
        last = w.parse().ok();
    }
    None
}

/// The files a search found and how often in each, in the order of the output. None when its
/// lines are not places.
fn found(out: &str) -> Value {
    let mut files: Vec<(&str, u64)> = Vec::new();
    for l in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let place = l.split_once(':').filter(|(_, rest)| rest.starts_with(|c: char| c.is_ascii_digit()));
        let path = match place {
            Some((path, _)) => path,
            None if !l.contains(' ') && !l.ends_with(':') && (l.contains('/') || l.contains('.')) => l,
            None => continue,
        };
        match files.iter_mut().find(|(p, _)| *p == path) {
            Some((_, n)) => *n += 1,
            None => files.push((path, 1)),
        }
    }
    if files.is_empty() {
        return Value::Null;
    }
    let total: u64 = files.iter().map(|(_, n)| n).sum();
    let shown: Vec<Value> = files.iter().take(FOUND).map(|(p, n)| json!({ "path": p, "n": n })).collect();
    json!({ "files": files.len(), "places": total, "list": shown })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(list: &[(&str, Value)]) -> Vec<Value> {
        let at = |i: usize| format!("2027-01-01T10:00:{:02}.500Z", i);
        list.iter()
            .enumerate()
            .map(|(i, (kind, data))| json!({ "seq": i + 1, "at": at(i), "task": "t1", "kind": kind, "data": data }))
            .collect()
    }

    fn whats(v: &Value) -> Vec<String> {
        let what = ["told", "said", "call", "note", "check", "end", "page"];
        v["items"].as_array().expect("items").iter().map(|i| what.iter().find(|w| !i[**w].is_null()).expect("one").to_string()).collect()
    }

    // spec: conversation.AC-001
    #[test]
    fn a_conversation_has_what_was_told_said_and_done_in_order() {
        let v = talk(&events(&[
            ("dispatched", json!({ "by": "human", "prompt": "Add a voucher" })),
            ("said", json!({ "text": "I read it first." })),
            ("tool", json!({ "call": "c1", "name": "Read", "detail": "{\"file_path\":\"/w/a.rs\",\"offset\":10,\"limit\":5}" })),
            ("tool_end", json!({ "call": "c1", "ok": true, "took_ms": 12, "text": "x" })),
            ("steered", json!({ "by": "human", "text": "And a test" })),
        ]), false, Some("/w"));
        assert_eq!(whats(&v), ["told", "said", "call", "told"]);
        let items = v["items"].as_array().expect("items");
        assert!(items.iter().all(|i| i["at"].as_i64().is_some_and(|at| at % 1000 == 500)), "{v}");
        let call = &items[2]["call"];
        assert_eq!((&call["kind"], &call["path"], &call["state"]), (&json!("read"), &json!("a.rs"), &json!("ok")));
        assert_eq!(call["lines"], json!([10, 14]));
        assert_eq!(v["from"], json!(6), "all is settled: only what is new is read next");
    }

    #[test]
    fn a_call_that_runs_is_read_again_and_one_with_no_end_is_unknown() {
        let mut list = vec![
            ("dispatched", json!({ "by": "human", "prompt": "Go" })),
            ("tool", json!({ "call": "c1", "name": "Bash", "detail": "{\"command\":\"make\",\"description\":\"Build it\"}" })),
            ("said", json!({ "text": "Building." })),
        ];
        let v = talk(&events(&list), false, None);
        assert_eq!(v["from"], json!(2));
        assert_eq!(v["items"][1]["call"]["title"], json!("Build it"));
        list.push(("turn_ended", json!({ "outcome": "done", "text": "Building." })));
        let v = talk(&events(&list), false, None);
        assert_eq!(v["items"][1]["call"]["state"], json!("unknown"));
        assert_eq!(v["items"][3]["end"], json!({ "state": "done", "text": null }), "its last words are not said twice");
    }

    // spec: conversation.AC-015
    #[test]
    fn work_that_a_restart_ended_says_so() {
        let v = talk(&events(&[
            ("tool", json!({ "call": "c1", "name": "Bash", "detail": "make" })),
            ("turn_ended", json!({ "outcome": "failed", "text": "fleetosd restarted" })),
        ]), false, None);
        assert_eq!(v["items"][0]["call"]["state"], json!("unknown"));
        assert_eq!(v["items"][1]["end"], json!({ "state": "failed", "text": "FleetOS restarted while it worked, so it did not finish." }));
    }

    #[test]
    fn a_request_is_on_its_call_and_the_words_of_the_answer_are_the_persons() {
        let ask = json!({ "tool": "Bash", "detail": "git push" });
        let held = "Use the other branch\nHeld for an answer (push) and denied. Only the commands ...";
        let v = talk(&events(&[
            ("tool", json!({ "call": "c1", "name": "Bash", "detail": "{\"command\":\"git push\"}" })),
            ("approval_needed", ask.clone()),
        ]), false, None);
        assert_eq!(v["items"][0]["call"]["asks"], json!(true));
        let v = talk(&events(&[
            ("tool", json!({ "call": "c1", "name": "Bash", "detail": "{\"command\":\"git push\"}" })),
            ("approval_needed", ask),
            ("approval_answered", json!({ "tool": "Bash", "allow": false, "by": "human", "note": held })),
        ]), false, None);
        assert_eq!(v["items"][0]["call"]["how"], json!("You did not allow it"));
        assert_eq!(v["items"][1]["told"]["text"], json!("Use the other branch"));
    }

    // spec: conversation.AC-009
    #[test]
    fn the_numbers_of_tests_are_those_of_the_output() {
        let n = |out: &str| tests(out, true).map(|t| (t["passed"].as_u64().expect("n"), t["failed"].as_u64().expect("n")));
        let cargo = "running 2 tests\ntest a ... ok\n\ntest result: ok. 69 passed; 0 failed; 1 ignored; 0 measured\n\ntest result: FAILED. 32 passed; 1 failed; 0 ignored\n";
        assert_eq!(n(cargo), Some((101, 1)));
        assert_eq!(n("=== RUN   TestA\n--- PASS: TestA (0.00s)\n--- FAIL: TestB (0.00s)\nFAIL\nFAIL\tx/y\t0.1s\n"), Some((1, 1)));
        assert_eq!(tests("ok  \tx/a\t0.1s\nok  \tx/b\t0.2s\nFAIL\tx/c\t0.1s\n", true), Some(json!({ "passed": 2, "failed": 1, "of": "package" })));
        assert_eq!(n("====== 3 failed, 12 passed, 1 skipped in 0.12s ======"), Some((12, 3)));
        assert_eq!(n("Test Suites: 1 failed, 2 passed, 3 total\nTests:       1 failed, 11 passed, 12 total\n"), Some((11, 1)));
        assert_eq!(n("TAP version 13\nok 1 - a\nnot ok 2 - b\n1..2\n# tests 2\n# pass 1\n# fail 1\n"), Some((1, 1)));
        assert_eq!(n("TAP version 13\nok 1 - a\nok 2 - b\n1..2\n"), Some((2, 0)));
        for other in ["ok", "ok 3 files copied", "Everything passed", "", "2 passed the gate"] {
            assert_eq!(n(other), None, "{other}");
        }
        assert_eq!(tests(cargo, false), None, "a part of the output has not all numbers");
    }

    // spec: conversation.AC-010
    #[test]
    fn a_script_of_gateos_has_its_code_and_how_many_calls_it_made() {
        let begun = json!({ "call": "c1", "name": "mcp__gateos__run_code", "detail": "{\"code\":\"return 1\"}" });
        let with = |text: &str| {
            let v = talk(&events(&[("tool", begun.clone()), ("tool_end", json!({ "call": "c1", "ok": true, "text": text }))]), false, None);
            v["items"][0]["call"].clone()
        };
        let c = with("{\"result\":1,\"tool_calls\":3}");
        assert_eq!((&c["kind"], &c["command"], &c["inner"]), (&json!("code"), &json!("return 1"), &json!(3)));
        assert_eq!(with("1")["inner"], Value::Null);
    }

    #[test]
    fn the_tools_of_every_agent_have_their_kind() {
        for (tool, kind) in [
            ("read_file", "read"), ("edit_file", "edit"), ("run_command", "run"), ("bash", "run"), ("Grep", "find"),
            ("grep_search", "find"), ("WebSearch", "web"), ("list_dir", "find"), ("mcp__github__search_issues", "other"), ("TodoWrite", "other"),
        ] {
            let detail = if kind == "run" { "{\"command\":\"ls\"}" } else { "{}" };
            assert_eq!(kind_of(tool, detail), kind, "{tool}");
        }
    }

    #[test]
    fn a_search_says_which_files_it_found_things_in() {
        let f = found("src/a.rs:12:let x\nsrc/a.rs:40:let x\nsrc/b.rs:1:x\n");
        assert_eq!((&f["files"], &f["places"]), (&json!(2), &json!(3)));
        assert_eq!(found("Found 2 files\nsrc/a.rs\nsrc/b.rs")["files"], json!(2));
        assert_eq!(found("No matches found"), Value::Null);
    }
}
