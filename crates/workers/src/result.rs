//! How a tool call ended, from what each CLI says of it (specs/conversation.md R-008, R-009).
//!
//! Seen of each CLI on 2027-01-01 (tests/fixtures/*-tools.jsonl): all six say when a call ended,
//! with its text, and the change of an edit. agy and opencode call a command that ended with 3
//! `completed`, so the exit code they give beside it decides.

use serde::Serialize;
use serde_json::Value;

use crate::{Event, compact, str_at, text_of};

/// The most of one text that is kept: its first and last half of this.
pub const KEPT: usize = 8 * 1024;

/// The most of the change of one call that is kept, in bytes over all its files.
const DIFF_KEPT: usize = 32 * 1024;

/// What a call changed in one file: lines beginning with `@@`, ` `, `+` or `-`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    pub path: String,
    pub lines: Vec<String>,
}

/// `text` as it is kept, and how many bytes of it are left out in the middle.
pub fn keep(text: &str) -> (String, usize) {
    if text.len() <= KEPT {
        return (text.to_owned(), 0);
    }
    let mut head = KEPT / 2;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - KEPT / 2;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let left_out = tail - head;
    (format!("{}\n[{left_out} bytes left out]\n{}", &text[..head], &text[tail..]), left_out)
}

impl Event {
    /// A call begins. Its input is cut for the feed; one that was cut is also kept as
    /// [`keep`] keeps it, for the person who looks at it.
    pub(crate) fn tool(call: &str, name: impl Into<String>, input: Option<&Value>) -> Event {
        let detail = input.map(compact).unwrap_or_default();
        let whole = input.map(text_of).unwrap_or_default();
        let full = (whole != detail).then(|| keep(&whole).0);
        Event::Tool { call: call.to_owned(), name: name.into(), detail, full }
    }

    /// The call `call` ended. `ok` is `None` where the CLI does not say.
    pub(crate) fn tool_end(call: &str, ok: Option<bool>, text: &str, diff: Vec<FileDiff>) -> Event {
        let text = plain(text);
        let (kept, left_out) = keep(&text);
        Event::ToolEnd { call: call.to_owned(), ok, size: text.len(), text: kept, left_out, diff: bounded(diff) }
    }
}

/// `text` without terminal codes: colors, moves and titles (R-014).
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: to its final letter.
                Some('[') => while chars.next().is_some_and(|c| !('\u{40}'..='\u{7e}').contains(&c)) {},
                // OSC and the like: to BEL or ESC \.
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                // Choosing a character set takes one more.
                Some('(' | ')') => drop(chars.next()),
                _ => {}
            },
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\t' | '\r' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn bounded(diff: Vec<FileDiff>) -> Vec<FileDiff> {
    let mut left = DIFF_KEPT;
    diff.into_iter()
        .map(|mut f| {
            let fit = f.lines.iter().take_while(|l| {
                let fits = l.len() < left;
                left = left.saturating_sub(l.len() + 1);
                fits
            });
            let fit = fit.count();
            f.lines.truncate(fit);
            f.lines.iter_mut().for_each(|l| *l = plain(l));
            f
        })
        .filter(|f| !f.lines.is_empty())
        .collect()
}

/// The changed lines between two whole texts.
pub(crate) fn between(path: &str, old: &str, new: &str) -> FileDiff {
    let diff = similar::TextDiff::from_lines(old, new);
    let text = diff.unified_diff().context_radius(3).to_string();
    patch(path, &text)
}

/// The lines of a unified diff, without what names its files.
pub(crate) fn patch(path: &str, text: &str) -> FileDiff {
    let from = if text.starts_with("@@") { 0 } else { text.find("\n@@").map_or(text.len(), |at| at + 1) };
    let lines = text[from..].lines().filter(|l| !l.starts_with('\\')).map(str::to_owned).collect();
    FileDiff { path: path.to_owned(), lines }
}

/// A whole file that is new (`+`) or gone (`-`).
fn whole(path: &str, sign: char, text: &str) -> FileDiff {
    FileDiff { path: path.to_owned(), lines: text.lines().map(|l| format!("{sign}{l}")).collect() }
}

/// The text of MCP-like content blocks, or of a plain string.
pub(crate) fn blocks(content: &Value) -> String {
    match content {
        Value::Array(list) => list
            .iter()
            .filter_map(|b| str_at(b, "/text").or_else(|| str_at(b, "/content/text")))
            .collect::<Vec<_>>()
            .join("\n"),
        other => text_of(other),
    }
}

/// Claude Code's own record of a result: `tool_use_result` in stream-json, `toolUseResult` in the
/// transcript, `tool_response` of its hook.
pub(crate) fn claude_diff(result: &Value) -> Vec<FileDiff> {
    let Some(path) = str_at(result, "/filePath") else { return Vec::new() };
    let hunks = result.get("structuredPatch").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if hunks.is_empty() {
        let new = str_at(result, "/content").filter(|_| str_at(result, "/type") == Some("create"));
        return new.map(|text| whole(path, '+', text)).into_iter().collect();
    }
    let mut lines = Vec::new();
    for h in hunks {
        let n = |k: &str| h.get(k).and_then(Value::as_u64).unwrap_or(0);
        lines.push(format!("@@ -{},{} +{},{} @@", n("oldStart"), n("oldLines"), n("newStart"), n("newLines")));
        let of = h.get("lines").and_then(Value::as_array).into_iter().flatten();
        lines.extend(of.filter_map(Value::as_str).filter(|l| !l.starts_with('\\')).map(str::to_owned));
    }
    vec![FileDiff { path: path.to_owned(), lines }]
}

/// The calls that a `user` line of Claude Code ends, in stream-json or its transcript.
pub(crate) fn claude_ends(line: &Value) -> Vec<(String, Event)> {
    let list = line.pointer("/message/content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let results: Vec<&Value> = list.iter().filter(|b| str_at(b, "/type") == Some("tool_result")).collect();
    // The record beside them is of one call.
    let record = ["tool_use_result", "toolUseResult"].iter().find_map(|k| line.get(*k)).filter(|_| results.len() == 1);
    results
        .iter()
        .filter_map(|b| {
            let call = str_at(b, "/tool_use_id")?;
            let ok = b.get("is_error").and_then(Value::as_bool) != Some(true);
            let diff = record.map(claude_diff).unwrap_or_default();
            // That it changed the file is what the change itself says.
            let text = if diff.is_empty() { blocks(&b["content"]) } else { String::new() };
            Some((call.to_owned(), Event::tool_end(call, Some(ok), &text, diff)))
        })
        .collect()
}

/// What a hook's `tool_response` says, as the agent would read it.
pub(crate) fn claude_text(response: &Value) -> String {
    if let (Some(out), err) = (str_at(response, "/stdout"), str_at(response, "/stderr").unwrap_or("")) {
        return [out, err].iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join("\n");
    }
    if let Some(text) = str_at(response, "/file/content") {
        return text.to_owned();
    }
    for list in [response, &response["content"]] {
        if list.is_array() {
            let text = blocks(list);
            if !text.is_empty() {
                return text;
            }
        }
    }
    match response {
        // An edit: its change says it.
        r if r.get("structuredPatch").is_some() => String::new(),
        r => str_at(r, "/content").map_or_else(|| text_of(r), str::to_owned),
    }
}

/// The changes of a codex `fileChange`: a patch of one it updated, the whole text otherwise.
pub(crate) fn codex_diff(changes: &Value) -> Vec<FileDiff> {
    let list = changes.as_array().into_iter().flatten();
    list.filter_map(|c| {
        let (path, text) = (str_at(c, "/path")?, str_at(c, "/diff").unwrap_or(""));
        Some(match str_at(c, "/kind/type") {
            _ if text.starts_with("@@") || text.contains("\n@@") => patch(path, text),
            Some("add") => whole(path, '+', text),
            Some("delete") => whole(path, '-', text),
            _ => patch(path, text),
        })
    })
    .collect()
}

/// How an ACP call ended: whether it worked, its text and its change.
pub(crate) fn acp(u: &Value) -> (bool, String, Vec<FileDiff>) {
    let raw = u.get("rawOutput").unwrap_or(&Value::Null);
    let code = ["/exit_code", "/exitCode", "/metadata/exit"].iter().find_map(|p| raw.pointer(p)?.as_i64());
    let ok = str_at(u, "/status") == Some("completed") && code.unwrap_or(0) == 0;
    let content = u.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let diff = content
        .iter()
        .filter(|c| str_at(c, "/type") == Some("diff"))
        .filter_map(|c| Some(between(str_at(c, "/path")?, str_at(c, "/oldText").unwrap_or(""), str_at(c, "/newText").unwrap_or(""))))
        .collect();
    let said: Vec<&str> = content.iter().filter_map(|c| str_at(c, "/content/text")).map(unfenced).collect();
    let text = if said.is_empty() {
        raw.as_str().or_else(|| str_at(raw, "/output")).unwrap_or("").to_owned()
    } else {
        said.join("\n")
    };
    (ok, text, diff)
}

/// `text` without the code fence an agent may put around all of it.
fn unfenced(text: &str) -> &str {
    let inner = text.strip_prefix("```").and_then(|t| t.trim_end().strip_suffix("```"));
    inner.and_then(|t| t.split_once('\n')).filter(|(_, t)| !t.contains("```")).map_or(text, |(_, t)| t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // spec: conversation.AC-007
    #[test]
    fn a_long_text_keeps_its_ends_and_says_what_is_left_out() {
        let text = format!("first {} last", "é".repeat(2 * 1024 * 1024));
        let (kept, left_out) = keep(&text);
        assert!(kept.len() <= KEPT + 64, "{}", kept.len());
        assert!(kept.starts_with("first ") && kept.ends_with(" last"));
        assert!(kept.contains(&format!("[{left_out} bytes left out]")));
        assert_eq!(keep("short"), ("short".to_owned(), 0));
    }

    // spec: conversation.AC-006
    #[test]
    fn each_real_agent_s_calls_end_with_how_they_went() {
        use crate::tests::{Step, captured, run, spec};
        use fleetos_proto::AgentKind;
        let cases = [
            (AgentKind::Claude, include_str!("../tests/fixtures/claude-tools.jsonl")),
            (AgentKind::Codex, include_str!("../tests/fixtures/codex-tools.jsonl")),
            (AgentKind::Pi, include_str!("../tests/fixtures/pi-tools.jsonl")),
            (AgentKind::Agy, include_str!("../tests/fixtures/agy-tools.jsonl")),
            (AgentKind::Opencode, include_str!("../tests/fixtures/opencode-tools.jsonl")),
            (AgentKind::Agentos, include_str!("../tests/fixtures/agentos-tools.jsonl")),
        ];
        for (kind, lines) in cases {
            let mut p = crate::protocol(&spec(kind));
            let (_, events) = run(p.as_mut(), captured(lines).into_iter().map(Step::Line).collect());
            let began: Vec<&String> =
                events.iter().filter_map(|e| if let Event::Tool { call, .. } = e { Some(call) } else { None }).collect();
            let ends: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    Event::ToolEnd { call, ok, text, diff, .. } => Some((call, *ok, text.as_str(), diff)),
                    _ => None,
                })
                .collect();
            assert_eq!(began, ends.iter().map(|e| e.0).collect::<Vec<_>>(), "{kind}: each that began ended");
            assert!(began.iter().all(|c| !c.is_empty()), "{kind}");
            let [read, edit, shell] = &ends[..] else { panic!("{kind}: {ends:?}") };
            assert!(read.1 == Some(true) && read.2.contains("one") && read.2.contains("two"), "{kind}: {read:?}");
            assert_eq!(edit.1, Some(true), "{kind}");
            let lines: Vec<&str> = edit.3[0].lines.iter().map(String::as_str).collect();
            assert!(lines.contains(&"-two") && lines.contains(&"+three") && lines[0].starts_with("@@"), "{kind}: {lines:?}");
            assert!(edit.3[0].path.ends_with("a.txt"), "{kind}: {}", edit.3[0].path);
            assert_eq!(shell.1, Some(false), "{kind}: it ended with 3");
            assert!(shell.2.contains("out") && shell.2.contains("err") && !shell.2.contains("```"), "{kind}: {}", shell.2);
        }
    }

    #[test]
    fn terminal_codes_are_taken_out_and_text_stays() {
        assert_eq!(plain("\u{1b}[31mred\u{1b}[0m\r\n\u{1b}]0;title\u{7}ok\u{1b}(B\u{8}!"), "red\nok!");
        assert_eq!(plain("cut \u{1b}["), "cut ");
        assert_eq!(plain("\u{1b}]8;;http://x\u{1b}\\link"), "link");
    }

    #[test]
    fn a_patch_is_read_without_its_file_names() {
        let p = patch("a", "Index: a\n====\n--- a\n+++ a\n@@ -1,2 +1,2 @@\n one\n-two\n+three\n\\ No newline at end of file\n");
        assert_eq!(p.lines, ["@@ -1,2 +1,2 @@", " one", "-two", "+three"]);
        assert!(patch("a", "nothing").lines.is_empty());
    }

    #[test]
    fn a_huge_change_is_cut() {
        let d = bounded(vec![whole("a", '+', &"line\n".repeat(20_000)), whole("b", '+', "x")]);
        assert!(d.iter().flat_map(|f| &f.lines).map(String::len).sum::<usize>() <= DIFF_KEPT);
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn a_hook_s_answer_is_read_as_the_agent_reads_it() {
        assert_eq!(claude_text(&json!({ "stdout": "out", "stderr": "err", "interrupted": false })), "out\nerr");
        assert_eq!(claude_text(&json!({ "type": "text", "file": { "content": "one\n" } })), "one\n");
        assert_eq!(claude_text(&json!([{ "type": "text", "text": "from mcp" }])), "from mcp");
        assert_eq!(claude_text(&json!({ "filePath": "/a", "structuredPatch": [] })), "");
        assert_eq!(claude_diff(&json!({ "type": "create", "filePath": "/a", "content": "x\ny\n", "structuredPatch": [] }))[0].lines, ["+x", "+y"]);
    }
}
