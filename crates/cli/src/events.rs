//! `fleetos events`: one live feed of what the workers do, one line per event (DESIGN.md 9.8).

use std::io::{ErrorKind, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use fleetos_daemon::{Client, Subject, only_words, subject};
use fleetos_proto::AgentKind;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};
use unicode_width::UnicodeWidthChar;

/// The event kinds the feed shows: what each worker is given, does and says, and how it ends.
/// Notes stay in `fleetos watch`.
pub(crate) const KINDS: [&str; 33] = [
    "plan",
    "ship",
    "triggered",
    "github_connected",
    "handled",
    "settings_changed",
    "scheduled",
    "schedule_cron",
    "standalone",
    "computer_online",
    "computer_offline",
    "schedule_added",
    "schedule_proposed",
    "schedule_approved",
    "schedule_on",
    "schedule_off",
    "schedule_removed",
    "dispatched",
    "tool",
    "said",
    "steered",
    "stalled",
    "approval_needed",
    "approval_auto",
    "approval_answered",
    "turn_ended",
    "check",
    "exited",
    "spawned",
    "cancel_requested",
    "script_started",
    "script_step",
    "script_ended",
];

/// What `--sessions` shows instead.
pub(crate) const SESSIONS: [&str; 2] = ["session_opened", "session_closed"];

/// The longest badge, `check failed`.
const BADGE_WIDTH: usize = 12;

/// Worker names up to this long keep the detail column aligned, such as `claude.myproject.w1`.
const WORKER_WIDTH: usize = 20;

/// Columns of the model, as wide as `gemini-4-neon-high`; a longer one is cut.
const MODEL_WIDTH: usize = 18;

/// Each agent kind's mark and color (256-color palette), so a busy feed reads at a glance.
pub(crate) fn agent(worker: &str) -> (&'static str, Color) {
    match worker.split('.').next().unwrap_or("").parse::<AgentKind>() {
        Ok(kind) => {
            let agent = kind.agent();
            (&agent.mark, agent.color.map_or(Color::Plain, Color::Kind))
        }
        Err(_) => ("•", Color::Plain),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Color {
    Plain,
    Green,
    Amber,
    Red,
    Dim,
    /// A 256-color palette entry.
    Kind(u8),
}

impl Color {
    pub(crate) fn paint(self, text: &str, on: bool) -> String {
        let code = match self {
            Color::Plain => return text.to_owned(),
            Color::Green => "32".to_owned(),
            Color::Amber => "33".to_owned(),
            Color::Red => "31".to_owned(),
            Color::Dim => "2".to_owned(),
            Color::Kind(n) => format!("38;5;{n}"),
        };
        if on && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
}

struct Style {
    color: bool,
    /// Columns to cut each line to; `None` leaves lines whole.
    width: Option<usize>,
}

impl Style {
    /// A terminal gets color and its own width. Anything else gets no color, and is cut only
    /// when `COLUMNS` asks for it.
    fn detect() -> Style {
        let terminal = std::io::stdout().is_terminal();
        let width = if terminal {
            terminal_size::terminal_size().map(|(w, _)| usize::from(w.0))
        } else {
            std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok())
        };
        Style {
            color: terminal,
            width: width.filter(|w| *w > 0),
        }
    }
}

/// Print the recent events, and with `follow` every new one until interrupted.
pub async fn run(
    client: Client,
    follow: bool,
    worker: Option<String>,
    kinds: &[&str],
    raw: bool,
) -> ExitCode {
    let mut since: Option<i64> = None;
    let style = Style::detect();
    if follow && !raw && style.color {
        println!("{}", header(&style));
    }
    loop {
        let timeout_s = if since.is_some() { 50 } else { 0 };
        let params =
            json!({ "since": since, "worker": worker, "kinds": kinds, "timeout_s": timeout_s });
        let answer = match client.call("events", params).await {
            Ok(a) => a,
            Err(e) => return crate::fail(e),
        };
        // Read each time: the terminal may have been resized.
        let style = Style::detect();
        let mut out = std::io::stdout().lock();
        for event in answer["events"].as_array().into_iter().flatten() {
            let line = if raw {
                event.to_string()
            } else {
                render(event, &local_time(event), &style)
            };
            match writeln!(out, "{line}") {
                Ok(()) => {}
                // The reader has seen enough, as with `| head`.
                Err(e) if e.kind() == ErrorKind::BrokenPipe => return ExitCode::SUCCESS,
                Err(e) => return crate::fail(e),
            }
        }
        if !follow {
            return ExitCode::SUCCESS;
        }
        since = answer["cursor"].as_i64().or(since);
    }
}

/// The card a terminal sees above a followed feed: what is shown, and each kind's mark.
fn header(style: &Style) -> String {
    let title = " FleetOS events · following ";
    let kinds = AgentKind::all();
    let marks: Vec<String> = kinds
        .iter()
        .map(|kind| {
            let (mark, color) = agent(kind.as_str());
            format!("{} {kind}", color.paint(mark, true))
        })
        .collect();
    let legend = marks.join("  ");
    // Each mark is one column wide, so the legend is as wide as its plain text.
    let legend_width = kinds.iter().map(|k| k.as_str().len() + 2).sum::<usize>() + 2 * (kinds.len() - 1);
    let width = style.width.unwrap_or(80).min(80);
    let dim = |t: &str| Color::Dim.paint(t, true);
    if width < legend_width + 4 {
        return dim(title.trim());
    }
    let inner = width - 2;
    let top = format!(
        "{}{}{}",
        dim("╭─"),
        title,
        dim(&format!("{}╮", "─".repeat(inner - title.chars().count() - 1)))
    );
    let mid = format!(
        "{} {legend}{} {}",
        dim("│"),
        " ".repeat(inner - legend_width - 2),
        dim("│")
    );
    let bottom = dim(&format!("╰{}╯", "─".repeat(inner)));
    format!("{top}\n{mid}\n{bottom}")
}

/// When the event happened, as local `HH:MM:SS`; marked `Z` if the offset cannot be read.
fn local_time(event: &Value) -> String {
    let Some(at) = event["at"]
        .as_str()
        .and_then(|a| OffsetDateTime::parse(a, &Rfc3339).ok())
    else {
        return "--:--:--".into();
    };
    let (at, zone) = match UtcOffset::local_offset_at(at) {
        Ok(offset) => (at.to_offset(offset), ""),
        Err(_) => (at.to_offset(UtcOffset::UTC), "Z"),
    };
    format!(
        "{:02}:{:02}:{:02}{zone}",
        at.hour(),
        at.minute(),
        at.second()
    )
}

fn render(event: &Value, time: &str, style: &Style) -> String {
    let kind = event["kind"].as_str().unwrap_or("");
    let worker = event["worker"].as_str().unwrap_or("");
    let model = event["model"].as_str();
    let mut left = style.width.unwrap_or(usize::MAX);
    // The cut is made on the plain text, piece by piece, so no color code is ever split.
    let mut line = String::new();
    for (text, color) in line_pieces(time, kind, &event["data"], worker, model) {
        let (text, used, whole) = fit(&text, left);
        line.push_str(&color.paint(&text, style.color));
        if !whole {
            break;
        }
        left -= used;
    }
    line.trim_end().to_owned()
}

/// One event's line, piece by piece with each color: time, badge, the agent kind's mark,
/// worker, model and detail. The feed and `fleetos console`'s activity card both draw it.
pub(crate) fn line_pieces(
    time: &str,
    kind: &str,
    data: &Value,
    worker: &str,
    model: Option<&str>,
) -> [(String, Color); 6] {
    let (badge, color, detail) = describe(kind, data);
    let (mark, kind_color) = agent(worker);
    // A session says nothing of its model.
    let model = if SESSIONS.contains(&kind) { String::new() } else { model_name(model) };
    let (model, used, _) = fit(&model, MODEL_WIDTH);
    let model_pad = " ".repeat(MODEL_WIDTH - used);
    [
        (time.to_owned(), Color::Dim),
        (format!("  {badge:<BADGE_WIDTH$}"), color),
        (format!("  {mark} "), kind_color),
        (format!("{:<WORKER_WIDTH$}", one_line(worker)), Color::Plain),
        (format!("  {model}{model_pad}"), Color::Dim),
        (format!("  {}", one_line(&detail)), Color::Plain),
    ]
}

/// A model id as shown: without a provider prefix before the last `/`, and `default` when
/// the worker has none to name.
pub(crate) fn model_name(model: Option<&str>) -> String {
    let id = one_line(model.unwrap_or(""));
    match id.rsplit('/').next() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "default".to_owned(),
    }
}

/// `text` cut to `columns`, ending in `…` when something was left out: the text, the columns
/// it takes, and whether it is whole.
pub(crate) fn fit(text: &str, columns: usize) -> (String, usize, bool) {
    let width = |c: char| c.width().unwrap_or(0);
    let full: usize = text.chars().map(width).sum();
    if full <= columns {
        return (text.to_owned(), full, true);
    }
    let mut out = String::new();
    let mut used = 0;
    if columns > 0 {
        for c in text.chars() {
            if used + width(c) > columns - 1 {
                break;
            }
            used += width(c);
            out.push(c);
        }
        out.push('…');
        used += 1;
    }
    (out, used, false)
}

/// Text from a worker on one line, without the control characters that could drive the
/// terminal. Only line breaks and tabs become spaces, so a command keeps its spacing.
pub(crate) fn one_line(text: &str) -> String {
    text.trim()
        .chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// An event the consoles leave out of their feed: one with no badge of its own (`ready`,
/// `started`, `note`, ...), which says nothing a person acts on (DESIGN.md 16.31).
pub(crate) fn quiet(event: &Value) -> bool {
    let kind = event["kind"].as_str().unwrap_or("");
    SESSIONS.contains(&kind) || describe(kind, &event["data"]).0 == "event"
}

/// The badge, its color and the detail of an event.
pub(crate) fn describe(kind: &str, data: &Value) -> (&'static str, Color, String) {
    let field = |key: &str| data[key].as_str().unwrap_or("");
    match kind {
        // A run of a schedule starts: which one, and why it exists.
        "scheduled" => {
            let late = match field("note") {
                "" => String::new(),
                note => format!(" ({note})"),
            };
            let detail = format!("{}: {}{late}", field("schedule"), field("why"));
            ("scheduled", Color::Plain, detail)
        }
        "plan" => {
            let (state, done) = (field("state"), data["done"].as_u64().unwrap_or(0));
            let color = match state {
                "done" => Color::Green,
                "failed" | "stuck" => Color::Red,
                _ => Color::Plain,
            };
            let steps = data["steps"].as_u64().filter(|n| *n > 0);
            ("plan", color, format!("{state}{}", steps.map_or_else(String::new, |n| format!(", {done} of {n} steps done"))))
        }
        "triggered" => ("starts", Color::Plain, field("text").to_owned()),
        "github_connected" => ("github", Color::Green, format!("{} tells FleetOS now", field("repo"))),
        "schedule_added" | "schedule_proposed" => {
            let badge = if kind == "schedule_added" { "schedule" } else { "proposed" };
            let color = if kind == "schedule_added" { Color::Plain } else { Color::Amber };
            let when = match field("cron") {
                "" => field("words").to_owned(),
                cron => format!("cron {cron}"),
            };
            let detail = format!("by {}, {when}: {}", field("by"), field("why"));
            (badge, color, detail)
        }
        "schedule_approved" => ("approved", Color::Green, format!("by {}", field("by"))),
        // A script (DESIGN.md 16.34): its steps wake the consoles but are not shown here.
        "script_started" => {
            let by = match field("schedule") {
                "" => field("caller").to_owned(),
                s => format!("schedule {s}"),
            };
            ("script", Color::Plain, format!("{by}: {}", field("code_head")))
        }
        "script_ended" => {
            let color = if field("state") == "done" { Color::Green } else { Color::Red };
            ("script", color, format!("{}: {}", field("state"), field("text")))
        }
        "schedule_on" => ("on", Color::Green, format!("by {}", field("by"))),
        "schedule_off" => ("off", Color::Amber, format!("by {}", field("by"))),
        "computer_online" => ("host", Color::Green, "connected".to_owned()),
        "computer_offline" => ("host", Color::Amber, "disconnected".to_owned()),
        "standalone" => (
            "alone",
            Color::Plain,
            if data["on"] == json!(true) { "on: no other computer controls this one" } else { "off" }.to_owned(),
        ),
        "schedule_cron" => ("when", Color::Plain, format!("{} (by {})", field("words"), field("by"))),
        "settings_changed" => ("settings", Color::Dim, format!("changed: {}", field("what"))),
        "handled" => ("handled", Color::Dim, format!("by {}", field("by"))),
        "ship" => {
            let words = match field("what") {
                "committed" => "committed its changes",
                "opened" => "opened a pull request",
                "sent" => "sent what GitHub said to the agent",
                _ => "the pull request changed on GitHub",
            };
            ("ship", Color::Dim, words.to_owned())
        }
        "schedule_removed" => ("removed", Color::Amber, format!("by {}", field("by"))),
        "dispatched" => {
            let first = field("prompt").trim().lines().next().unwrap_or("");
            ("task", Color::Plain, first.to_owned())
        }
        "steered" => {
            let first = field("text").trim().lines().next().unwrap_or("");
            ("steer", Color::Amber, first.to_owned())
        }
        "stalled" => ("stalled", Color::Amber, field("note").to_owned()),
        "tool" => {
            let tool = field("name");
            let call = json!({ "tool": tool, "detail": field("detail"), "cwd": data["cwd"] });
            let said = call_text(&call);
            // A command or a path says little without the tool that ran it.
            let detail = if said.starts_with(tool) {
                said
            } else {
                format!("{tool} {said}")
            };
            ("tool", Color::Plain, detail)
        }
        // A worker's narration between its tool calls, its first line.
        "said" => {
            let first = field("text").trim().lines().next().unwrap_or("");
            ("said", Color::Plain, first.to_owned())
        }
        "approval_needed" => ("ask", Color::Amber, call_text(data)),
        "approval_auto" => ("auto", Color::Green, call_text(data)),
        "approval_answered" => {
            let (badge, color) = match data["allow"].as_bool() {
                Some(true) => ("allow", Color::Green),
                Some(false) => ("deny", Color::Amber),
                // At the agent's own dialog, which does not say what the answer was.
                None => ("answered", Color::Green),
            };
            let note = match field("note") {
                "" => String::new(),
                note => format!(": {note}"),
            };
            let detail = format!("{} (by {}{note})", call_text(data), field("by"));
            (badge, color, detail)
        }
        "turn_ended" => {
            let (badge, color) = match field("outcome") {
                "done" => ("done", Color::Green),
                "cancelled" => ("cancelled", Color::Amber),
                _ => ("failed", Color::Red),
            };
            let first = field("text").trim().lines().next().unwrap_or("");
            (badge, color, first.to_owned())
        }
        "check" => {
            let (badge, color) = if data["passed"] == json!(true) {
                ("check ok", Color::Green)
            } else {
                ("check failed", Color::Red)
            };
            // A command's last line is the one that says how it went.
            let last = field("output").trim().lines().last().unwrap_or("");
            (badge, color, last.to_owned())
        }
        "exited" => {
            let code = match data["code"].as_i64() {
                Some(code) => format!("code {code}"),
                None => "no exit code".into(),
            };
            let detail = match field("stderr").trim().lines().last() {
                Some(last) => format!("{code}: {last}"),
                None => code,
            };
            ("exited", Color::Red, detail)
        }
        "spawned" => {
            let model = match field("model") {
                "" => String::new(),
                model => format!("{model} "),
            };
            let detail = format!("{model}in {}", field("cwd"));
            ("spawned", Color::Plain, detail)
        }
        "cancel_requested" => {
            let wrap_up = if data["wrap_up"] == json!(true) {
                ", wrap up first"
            } else {
                ""
            };
            let detail = format!("by {}{wrap_up}", field("by"));
            ("cancel", Color::Amber, detail)
        }
        "session_opened" => ("joined", Color::Green, String::new()),
        "session_closed" => ("left", Color::Dim, String::new()),
        _ => ("event", Color::Plain, kind.to_owned()),
    }
}

/// A tool call as a person would say it: the command, the files, or the tool and its detail.
pub(crate) fn call_text(data: &Value) -> String {
    let tool = data["tool"].as_str().unwrap_or("");
    let detail = data["detail"].as_str().unwrap_or("");
    match subject(tool, detail) {
        Subject::Command(command) => command,
        Subject::Paths(paths) => {
            let cwd = data["cwd"].as_str();
            let shown: Vec<&str> = paths.iter().map(|p| relative(p, cwd)).collect();
            shown.join(", ")
        }
        Subject::Other => match only_words(detail) {
            Some(words) => format!("{tool}, in its own words: {words}"),
            None => format!("{tool} {detail}"),
        },
    }
}

/// `path` relative to the worker's `cwd`, or as it is when it is not inside.
pub(crate) fn relative<'a>(path: &'a str, cwd: Option<&str>) -> &'a str {
    let Some(cwd) = cwd else {
        return path;
    };
    // A CLI may report the resolved form of a cwd behind a symlink (macOS `/tmp`).
    let resolved = std::fs::canonicalize(cwd).ok();
    [Some(Path::new(cwd)), resolved.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|base| Path::new(path).strip_prefix(base).ok())
        .and_then(Path::to_str)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, data: Value) -> Value {
        json!({ "kind": kind, "worker": "pi.proj.w1", "data": data })
    }

    #[test]
    fn header_card_lines_line_up_at_any_width() {
        let plain = |t: &str| {
            let mut out = String::new();
            let mut esc = false;
            for c in t.chars() {
                match (esc, c) {
                    (false, '\x1b') => esc = true,
                    (true, 'm') => esc = false,
                    (false, c) => out.push(c),
                    _ => {}
                }
            }
            out
        };
        for width in [Some(30), Some(60), Some(110), None] {
            let card = plain(&header(&Style { color: true, width }));
            let widths: Vec<usize> = card.lines().map(|l| l.chars().count()).collect();
            if width.is_some_and(|w| w < 50) {
                // Too narrow for the card: a title line that fits.
                assert_eq!(card, "FleetOS events · following");
                continue;
            }
            assert_eq!(widths.len(), 3, "{card}");
            assert!(widths[0] <= width.unwrap_or(80), "{card}");
            assert!(widths.iter().all(|w| *w == widths[0]), "{width:?}: {widths:?}\n{card}");
        }
    }

    #[test]
    fn the_model_column_keeps_its_width() {
        let style = Style {
            color: false,
            width: None,
        };
        let line = |model: Value| {
            let mut event = event("cancel_requested", json!({ "by": "human" }));
            event["model"] = model;
            render(&event, "10:11:12", &style)
        };
        let before = "10:11:12  cancel        π pi.proj.w1            ";
        for (model, column) in [
            (json!("claude-sonnet-5-5"), "claude-sonnet-5-5 "),
            // A provider prefix is dropped.
            (json!("opencode-go/claude-haiku-5-5"), "claude-haiku-5-5  "),
            (json!("openrouter/meta/llama-4"), "llama-4           "),
            // A long id is cut.
            (json!("claude-sonnet-4-5-20250929"), "claude-sonnet-4-5…"),
            (Value::Null, "default           "),
        ] {
            assert_eq!(line(model), format!("{before}{column}  by human"));
        }
    }

    #[test]
    fn color_marks_time_badge_and_agent_kind_only() {
        let style = Style {
            color: true,
            width: None,
        };
        let line = render(
            &event(
                "turn_ended",
                json!({ "outcome": "done", "text": "ok\nmore" }),
            ),
            "10:11:12",
            &style,
        );
        assert_eq!(
            line,
            "\x1b[2m10:11:12\x1b[0m\x1b[32m  done        \x1b[0m\x1b[38;5;220m  π \x1b[0mpi.proj.w1          \x1b[2m  default           \x1b[0m  ok"
        );
    }

    #[test]
    fn each_badge_has_its_color() {
        let color = |kind: &str, data: Value| {
            let (badge, color, _) = describe(kind, &data);
            (badge, color.paint("x", true))
        };
        let green = "\x1b[32mx\x1b[0m".to_owned();
        let amber = "\x1b[33mx\x1b[0m".to_owned();
        let red = "\x1b[31mx\x1b[0m".to_owned();
        assert_eq!(color("approval_auto", json!({})), ("auto", green.clone()));
        assert_eq!(
            color("approval_answered", json!({ "allow": true })),
            ("allow", green.clone())
        );
        assert_eq!(
            color("approval_answered", json!({ "allow": false })),
            ("deny", amber.clone())
        );
        // Answered in the terminal: not known to be a denial.
        let at_dialog = json!({ "by": "terminal" });
        assert_eq!(color("approval_answered", at_dialog), ("answered", green.clone()));
        assert_eq!(color("approval_needed", json!({})), ("ask", amber.clone()));
        assert_eq!(
            color("turn_ended", json!({ "outcome": "failed" })),
            ("failed", red.clone())
        );
        assert_eq!(
            color("check", json!({ "passed": false })),
            ("check failed", red.clone())
        );
        assert_eq!(
            color("check", json!({ "passed": true })),
            ("check ok", green)
        );
        assert_eq!(color("exited", json!({})), ("exited", red));
    }

    #[test]
    fn a_colored_line_is_cut_by_its_visible_columns() {
        let style = Style {
            color: true,
            width: Some(12),
        };
        let line = render(&event("exited", json!({})), "10:11:12", &style);
        assert_eq!(line, "\x1b[2m10:11:12\x1b[0m\x1b[31m  e…\x1b[0m");
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(fit("休息好休息好", 7), ("休息好…".into(), 7, false));
        assert_eq!(fit("休息好", 6), ("休息好".into(), 6, true));
    }

    #[test]
    fn a_command_cut_short_is_still_shown_as_text() {
        let detail = format!(r#"{{"command":"echo \"{}\..."#, "a".repeat(300));
        let shown = call_text(&json!({ "tool": "Bash", "detail": detail }));
        assert_eq!(shown, format!("echo \"{}...", "a".repeat(300)));
    }

    #[test]
    fn worker_text_cannot_drive_the_terminal() {
        assert_eq!(one_line("a\x1b[2J\r\n\tb"), "a[2J  b");
    }
}
