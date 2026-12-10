//! What a dispatch asks of a task's final text (finish condition, JSON answer) and how the
//! supervisor reads the answer back. DESIGN.md section 5.2.

use serde_json::Value;

/// The line a worker ends its final message with when it could not do the task, so the task
/// ends `failed` rather than `done` (DESIGN.md 16.33).
pub(super) const NOT_DONE: &str = "NOT DONE:";

/// The prompt a worker gets: the dispatch's prompt, then the finish condition and the answer
/// format when given, then how to say it could not do it.
pub(super) fn task_prompt(
    prompt: &str,
    done_when: Option<&str>,
    expects_json: bool,
    shape: Option<&str>,
) -> String {
    let mut out = prompt.to_string();
    if let Some(done) = done_when {
        out.push_str(&format!(
            "\n\nYou are done when: {done}. End your turn with a final report once it holds."
        ));
    }
    if expects_json {
        let shaped = shape
            .map(|s| format!(", shaped like {s}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "\n\nEnd your final message with exactly one JSON object{shaped} in a ```json block, and nothing after it. The supervisor reads that object as data."
        ));
    }
    let instead = if expects_json { " instead of the JSON object" } else { "" };
    out.push_str(&format!(
        "\n\nIf you could not do what was asked, end your final message with one line{instead}: {NOT_DONE} <why, in one sentence>"
    ));
    out
}

/// Why a worker said it could not do its task: the text after [`NOT_DONE`] on one of the last
/// lines of its final message, markdown emphasis or code marks around it allowed.
pub(super) fn not_done(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .find_map(|l| {
            let bare = l.trim_matches(|c| matches!(c, '*' | '`' | '_' | '>' | ' '));
            bare.strip_prefix(NOT_DONE)
                .map(|why| why.trim_matches(|c| matches!(c, '*' | '`' | '_' | ' ')).to_owned())
        })
}

/// The last JSON object in a final text: the last ```json fenced block that parses to an
/// object, else the last balanced {...} span that parses to an object. Strings with braces
/// inside are handled by trying serde_json from each '{' (scan from the end).
pub(super) fn last_json_object(text: &str) -> Option<Value> {
    if let Some(v) = last_fenced_object(text) {
        return Some(v);
    }
    for (i, _) in text.char_indices().rev().filter(|(_, c)| *c == '{') {
        // A span starting here: parse one value and ignore what follows it.
        let mut stream = serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>();
        if let Some(Ok(v @ Value::Object(_))) = stream.next() {
            // The outermost object wins over one nested inside it: keep scanning back only
            // while the object found here is itself inside an earlier one that parses.
            return Some(outermost(text, i, v));
        }
    }
    None
}

/// Walk back from a found object to an enclosing object that also parses and still covers it.
fn outermost(text: &str, at: usize, found: Value) -> Value {
    let mut best = found;
    for (i, _) in text[..at].char_indices().rev().filter(|(_, c)| *c == '{') {
        let mut stream = serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(v @ Value::Object(_))) if i + stream.byte_offset() > at => best = v,
            _ => {}
        }
    }
    best
}

fn last_fenced_object(text: &str) -> Option<Value> {
    let mut found = None;
    let mut rest = text;
    while let Some(start) = rest.find("```json") {
        let body = &rest[start + "```json".len()..];
        let Some(end) = body.find("```") else { break };
        if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(body[..end].trim()) {
            found = Some(v);
        }
        rest = &body[end + 3..];
    }
    found
}

/// What the supervisor's mail says when a task that expects json ends: the object uncut, or
/// that it is missing or invalid.
pub(super) fn json_mail_line(value: Option<&Value>) -> String {
    match value {
        Some(v) => format!("result_json: {v}"),
        None => "result_json: missing or invalid (the final text has no JSON object; read it with fleetos_result)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_with_neither_only_says_how_to_fail() {
        let how = "\n\nIf you could not do what was asked, end your final message with one line: NOT DONE: <why, in one sentence>";
        assert_eq!(task_prompt("do it", None, false, None), format!("do it{how}"));
        assert_eq!(task_prompt("do it", None, false, Some("{a}")), format!("do it{how}"));
    }

    #[test]
    fn not_done_is_read_from_the_last_lines() {
        let said = "I searched for the Slack tools.\n\n**NOT DONE:** the Slack tools are not loaded.\n";
        assert_eq!(not_done(said).as_deref(), Some("the Slack tools are not loaded."));
        assert_eq!(not_done("Done.\n`NOT DONE: no access`").as_deref(), Some("no access"));
        assert_eq!(not_done("All 7 tests pass."), None);
        // Quoted earlier in a long message is not the ending.
        assert_eq!(not_done("NOT DONE: earlier\na\nb\nc\nAll done."), None);
    }

    #[test]
    fn prompt_with_both_appends_both() {
        let p = task_prompt("do it", Some("tests pass"), true, Some("{\"ok\": bool}"));
        assert!(p.starts_with("do it\n\nYou are done when: tests pass. End your turn"));
        assert!(
            p.contains("exactly one JSON object, shaped like {\"ok\": bool} in a ```json block")
        );
        assert!(p.contains("The supervisor reads that object as data."));
        assert!(p.ends_with("one line instead of the JSON object: NOT DONE: <why, in one sentence>"));
        let no_shape = task_prompt("x", None, true, None);
        assert!(no_shape.contains("one JSON object in a ```json block"));
    }

    #[test]
    fn fenced_block_wins() {
        let t = "{\"a\": 1}\n```json\n{\"b\": 2}\n```\nthen {\"c\": 3}";
        assert_eq!(last_json_object(t), Some(json!({"b": 2})));
    }

    #[test]
    fn last_fenced_of_two() {
        let t = "```json\n{\"a\": 1}\n```\nand\n```json\n{\"b\": 2}\n```";
        assert_eq!(last_json_object(t), Some(json!({"b": 2})));
    }

    #[test]
    fn last_of_two_bare_objects() {
        let t = "first {\"a\": 1} then {\"b\": 2}";
        assert_eq!(last_json_object(t), Some(json!({"b": 2})));
    }

    #[test]
    fn object_after_prose() {
        let t = "All done, here it is: {\"ok\": true, \"n\": 3}";
        assert_eq!(last_json_object(t), Some(json!({"ok": true, "n": 3})));
    }

    #[test]
    fn braces_inside_strings() {
        let t = "result {\"s\": \"a } b { c\", \"k\": 1}";
        assert_eq!(last_json_object(t), Some(json!({"s": "a } b { c", "k": 1})));
    }

    #[test]
    fn arrays_alone_are_not_objects() {
        assert_eq!(last_json_object("[1, 2, 3]"), None);
        assert_eq!(last_json_object("```json\n[1, [2]]\n```"), None);
    }

    #[test]
    fn invalid_gives_none() {
        assert_eq!(last_json_object("no json here"), None);
        assert_eq!(last_json_object("{\"a\": "), None);
        assert_eq!(last_json_object("```json\n{oops}\n```"), None);
    }

    #[test]
    fn nested_returns_the_outer_object() {
        let t = "x {\"outer\": {\"inner\": 1}, \"k\": [2]}";
        assert_eq!(
            last_json_object(t),
            Some(json!({"outer": {"inner": 1}, "k": [2]}))
        );
    }

    #[test]
    fn mail_line_says_object_or_missing() {
        assert_eq!(
            json_mail_line(Some(&json!({"a": 1}))),
            "result_json: {\"a\":1}"
        );
        assert!(json_mail_line(None).starts_with("result_json: missing or invalid"));
    }
}
