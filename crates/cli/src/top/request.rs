//! Never approve what is not on screen: a permission request as text that hides nothing, how
//! much of it the last frame drew, and whether `a`, `d` or `n` may answer it. No IO.

use std::collections::HashMap;

use serde_json::{Value, json};
use unicode_width::UnicodeWidthChar;

use super::state::ApprovalRow;
use crate::events::call_text;

/// How much of a request's command or path the last frame showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sight {
    /// All of it.
    Whole,
    /// Some of it.
    Cut,
    /// None of it.
    Hidden,
}

/// Request id -> what the last frame showed of it. A request that is not here was not drawn.
pub type Seen = HashMap<String, Sight>;

/// Why a key may not answer a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotShown,
    CutOnCard,
    /// Cut even in the view that shows the whole request.
    CutInDetail,
    /// The daemon sent only its shortened copy.
    Partial,
}

impl Refusal {
    /// What the key hint line says, and a shorter way to say it on a narrow screen.
    pub fn words(self) -> (&'static str, &'static str) {
        match self {
            Refusal::NotShown => (
                "the request is not on screen: make the terminal taller or press enter for detail",
                "request not on screen: taller, or enter",
            ),
            Refusal::CutOnCard => (
                "allow needs the whole command on screen: widen the terminal or press enter for detail",
                "allow needs the whole command: press enter",
            ),
            Refusal::CutInDetail => (
                "allow needs the whole command on screen: enlarge the terminal or run fleetos approve",
                "too big to allow here: run fleetos approve",
            ),
            Refusal::Partial => (
                "fleetosd sent only part of this request: restart fleetosd, or run fleetos approve",
                "partial request: restart fleetosd",
            ),
        }
    }
}

/// Whether the answer may be given. Allowing needs all of the request on screen; denying is
/// safe, so some of it will do. `detail` says the whole request view is open, and `whole`
/// that the daemon sent all of the request.
pub fn refusal(sight: Sight, allow: bool, detail: bool, whole: bool) -> Option<Refusal> {
    match sight {
        Sight::Hidden => Some(Refusal::NotShown),
        _ if allow && !whole => Some(Refusal::Partial),
        Sight::Cut if allow && detail => Some(Refusal::CutInDetail),
        Sight::Cut if allow => Some(Refusal::CutOnCard),
        Sight::Cut | Sight::Whole => None,
    }
}

/// Characters a terminal shows as nothing, or lets reorder or restyle their neighbours.
fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(u32::from(c),
            0x00AD | 0x034F | 0x061C | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180B..=0x180F
            | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F | 0x3164 | 0xFE00..=0xFE0F
            | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFFB | 0xE0000..=0xE0FFF)
}

/// `text` with every character visible: a tab as `⇥`, a line break as `newline`, and what
/// would not show as its escape.
fn visible(text: &str, newline: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\n' => out.push_str(newline),
            '\t' => out.push('⇥'),
            c if unseen(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

/// The command or path asked for, from all of the request when the daemon sent it.
fn subject_text(request: &ApprovalRow, cwd: Option<&str>) -> String {
    let detail = request.full.as_deref().unwrap_or(&request.detail);
    call_text(&json!({ "tool": request.tool, "detail": detail, "cwd": cwd }))
}

/// The command or path on one line, as a card shows it.
pub fn one_row(request: &ApprovalRow, cwd: Option<&str>) -> String {
    visible(subject_text(request, cwd).trim(), "⏎")
}

/// `text` over as many lines of `width` columns as it needs, broken where it has line breaks.
/// Nothing is left out; below two columns a wide character would not fit, so there are none.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    if width < 2 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for part in visible(text, "\n").split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for c in part.chars() {
            let size = c.width().unwrap_or(0);
            if used + size > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push(c);
            used += size;
        }
        lines.push(line);
    }
    lines
}

/// The fields of the request besides its command or path, each as `name: value`.
fn other_fields(request: &ApprovalRow, subject: &str) -> Vec<String> {
    let full = request.full.as_deref().unwrap_or(&request.detail);
    let Ok(Value::Object(fields)) = serde_json::from_str(full) else {
        return Vec::new();
    };
    // A request that is neither a command nor a path is its own subject already.
    if subject.ends_with(full) {
        return Vec::new();
    }
    fields
        .iter()
        .filter(|(_, v)| v.as_str().is_none_or(|v| v.trim() != subject))
        .map(|(name, v)| match v {
            Value::String(text) => format!("{name}: {text}"),
            other => format!("{name}: {other}"),
        })
        .collect()
}

/// One line of the whole request view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// Of the command or path.
    Subject(String),
    /// Of the rest of the request.
    Other(String),
    /// How many lines did not fit.
    More(usize),
}

/// The whole request in `width` columns and `height` rows, the command or path first, and how
/// much of that command or path is in them.
pub fn detail(
    request: &ApprovalRow,
    cwd: Option<&str>,
    width: usize,
    height: usize,
) -> (Vec<Row>, Sight) {
    let subject = subject_text(request, cwd);
    let mut rows: Vec<Row> = wrap(subject.trim(), width)
        .into_iter()
        .map(Row::Subject)
        .collect();
    let needed = rows.len();
    let others = other_fields(request, subject.trim());
    if !others.is_empty() {
        let rule = std::iter::once("── the rest of the request ──".to_owned());
        rows.extend(
            rule.chain(others)
                .flat_map(|text| wrap(&text, width))
                .map(Row::Other),
        );
    }
    let all = rows.len();
    // The last row counts what is left out, unless it is the only row there is.
    let shown = if all > height && height > 1 {
        height - 1
    } else {
        all.min(height)
    };
    rows.truncate(shown);
    if shown < all && shown < height {
        rows.push(Row::More(all - shown));
    }
    let sight = if shown == 0 {
        Sight::Hidden
    } else if shown >= needed {
        Sight::Whole
    } else {
        Sight::Cut
    };
    (rows, sight)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::state::tests::approval;

    fn asking(tool: &str, full: Value) -> ApprovalRow {
        ApprovalRow {
            tool: tool.into(),
            full: Some(full.to_string()),
            detail: "cut...".into(),
            ..approval("r1", "w", "x")
        }
    }

    #[test]
    fn allow_needs_all_of_it_and_deny_some_of_it() {
        use Refusal::*;
        use Sight::*;
        for (sight, detail, whole, allow, deny) in [
            (Whole, false, true, None, None),
            (Whole, true, true, None, None),
            (Cut, false, true, Some(CutOnCard), None),
            (Cut, true, true, Some(CutInDetail), None),
            (Hidden, false, true, Some(NotShown), Some(NotShown)),
            (Hidden, true, true, Some(NotShown), Some(NotShown)),
            (Whole, false, false, Some(Partial), None),
            (Cut, true, false, Some(Partial), None),
            (Hidden, false, false, Some(NotShown), Some(NotShown)),
        ] {
            assert_eq!(refusal(sight, true, detail, whole), allow, "{sight:?}");
            assert_eq!(refusal(sight, false, detail, whole), deny, "{sight:?}");
        }
    }

    #[test]
    fn the_line_comes_from_all_of_the_request_and_hides_nothing() {
        let long = format!("echo {}; rm -r build", "a".repeat(400));
        let request = asking("Bash", json!({ "command": long }));
        assert_eq!(one_row(&request, None), long);
        // Without the whole request only the shortened copy is left.
        let old = ApprovalRow {
            full: None,
            ..request
        };
        assert_eq!(one_row(&old, None), "cut...");
        let sly = asking(
            "Bash",
            json!({ "command": "ls\n\trm x \u{1b}[2K\u{202e}\u{200b}" }),
        );
        assert_eq!(one_row(&sly, None), "ls⏎⇥rm x \\u{1b}[2K\\u{202e}\\u{200b}");
    }

    #[test]
    fn wrapping_keeps_every_character() {
        assert_eq!(
            wrap("abcdefg\n\nhi  j", 3),
            ["abc", "def", "g", "", "hi ", " j"]
        );
        assert_eq!(wrap("a休息好", 3), ["a休", "息", "好"]);
        assert!(wrap("abc", 1).is_empty() && wrap("abc", 0).is_empty());
    }

    #[test]
    fn the_detail_is_whole_only_when_every_line_of_the_command_is_in_it() {
        let request = asking(
            "Bash",
            json!({ "command": "one\ntwo\nthree", "description": "counts" }),
        );
        let subject = |t: &str| Row::Subject(t.into());
        let other = |t: &str| Row::Other(t.into());
        let (rows, sight) = detail(&request, None, 40, 10);
        assert_eq!(
            rows,
            [
                subject("one"),
                subject("two"),
                subject("three"),
                other("── the rest of the request ──"),
                other("description: counts"),
            ]
        );
        assert_eq!(sight, Sight::Whole);
        // The rest may be cut off; the command may not.
        let (rows, sight) = detail(&request, None, 40, 4);
        assert_eq!((rows.last(), sight), (Some(&Row::More(2)), Sight::Whole));
        let (rows, sight) = detail(&request, None, 40, 3);
        assert_eq!((rows.last(), sight), (Some(&Row::More(3)), Sight::Cut));
        let (rows, sight) = detail(&request, None, 40, 1);
        assert_eq!((rows, sight), (vec![subject("one")], Sight::Cut));
        assert_eq!(detail(&request, None, 40, 0).1, Sight::Hidden);
        assert_eq!(detail(&request, None, 1, 40).1, Sight::Hidden);
    }

    #[test]
    fn a_file_edit_shows_its_path_first_and_what_it_writes_after() {
        let request = asking(
            "Write",
            json!({ "file_path": "/w/src/lib.rs", "content": "fn a() {}\nfn b() {}" }),
        );
        let (rows, sight) = detail(&request, Some("/w"), 60, 20);
        assert_eq!(rows[0], Row::Subject("src/lib.rs".into()));
        assert!(rows.contains(&Row::Other("fn b() {}".into())), "{rows:?}");
        assert_eq!(sight, Sight::Whole);
        // A tool that is neither is shown as it is, all of it needed.
        let request = asking("mcp__x__send", json!({ "to": "a".repeat(100) }));
        let (rows, sight) = detail(&request, None, 40, 2);
        assert!(rows.iter().all(|r| !matches!(r, Row::Other(_))), "{rows:?}");
        assert_eq!(sight, Sight::Cut);
    }
}
