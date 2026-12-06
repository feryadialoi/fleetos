//! Drawing `fleetos top` inside one agent: its live view on the whole screen. A worker's task and
//! every event of it as it happens, with a held command whole where it fits; an agent that is
//! no worker, the asks to it and from it.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::draw::{
    amber, ask_activity, bold, border_style, card, clock, columns, dim, event_words, footer, line,
    mark, put, state_text, style, usage_text,
};
use super::layout;
use super::request::{self, Seen, Sight};
use super::state::{App, FeedEvent, NodeId, WorkerRow};
use crate::events::{model_name, one_line};

type Pieces = Vec<(String, Style)>;

/// Lines of a failed check's output shown under it.
const CHECK_LINES: usize = 3;

pub fn draw(buf: &mut Buffer, area: Rect, app: &App, now: i64, seen: &mut Seen) {
    let Some(id) = app.inside.clone() else {
        return;
    };
    if area.height == 0 {
        return;
    }
    let body = Rect {
        height: area.height - 1,
        ..area
    };
    let foot = Rect {
        y: area.y + body.height,
        height: 1,
        ..area
    };
    match app.worker(id.name()) {
        Some(worker) if matches!(id, NodeId::Worker(_)) => {
            if let Some(s) = worker_view(buf, body, app, worker, now) {
                seen.extend(Some(s));
            }
        }
        _ => agent_view(buf, body, app, id.name(), now),
    }
    footer(buf, foot, app, now);
}

/// How an agent's own interface shows its work: the bullet before what it says and does, and
/// how it words a tool call. Inside a worker, Claude reads like Claude Code, Codex like
/// Codex, agy like agy; the others keep their FleetOS mark.
struct Voice {
    bullet: &'static str,
    /// `Bash(cargo test)` as Claude Code words it, `Ran cargo test` as Codex and agy do.
    call: fn(tool: &str, detail: &str) -> String,
}

fn shell_tool(tool: &str) -> bool {
    matches!(
        tool.to_lowercase().as_str(),
        "bash" | "shell" | "command" | "run_command" | "execute" | "terminal" | "run_shell_command"
    )
}

fn voice(worker: &str) -> Voice {
    match worker.split('.').next().unwrap_or("") {
        "claude" => Voice {
            bullet: "●",
            call: |tool, detail| format!("{tool}({detail})"),
        },
        "codex" | "agy" => Voice {
            bullet: if worker.starts_with("codex") { "•" } else { "●" },
            call: |tool, detail| match shell_tool(tool) {
                true => format!("Ran {detail}"),
                false => format!("Called {tool} {detail}"),
            },
        },
        _ => Voice {
            bullet: crate::events::agent(worker).0,
            call: |tool, detail| format!("{tool} {detail}"),
        },
    }
}

/// A paragraph after the time: the bullet on its first row, then the text wrapped under it.
fn paragraph(app: &App, at: &str, bullet: (String, Style), text: &str, style: Style, width: usize) -> Vec<Pieces> {
    let lines = request::wrap(&one_line(text), width.saturating_sub(12).max(8));
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let lead = match i {
                0 => (format!("{}  ", clock(app, at)), dim()),
                _ => (" ".repeat(10), dim()),
            };
            let mark = match i {
                0 => bullet.clone(),
                _ => ("  ".to_owned(), Style::new()),
            };
            vec![lead, mark, (line, style)]
        })
        .collect()
}

/// One event as rows. What the worker said and the tools it called read as its own interface
/// shows them (see [`Voice`]), whole and wrapped; the rest, FleetOS's own events, as a badge and
/// a line, a failed check with the end of its output under it.
fn event_rows(app: &App, event: &FeedEvent, worker: &WorkerRow, width: usize) -> Vec<Pieces> {
    let voice = voice(&worker.name);
    let (_, kind_style) = mark(&worker.name);
    if event.kind == "said" {
        let text = event.data["text"].as_str().unwrap_or("").trim();
        let bullet = (format!("{} ", voice.bullet), bold());
        return paragraph(app, &event.at, bullet, text, Style::new(), width);
    }
    if event.kind == "tool" {
        let (_, _, detail) = event_words(event, Some(&worker.cwd));
        let detail = one_line(&detail);
        let (tool, rest) = detail.split_once(' ').unwrap_or((detail.as_str(), ""));
        let bullet = (format!("{} ", voice.bullet), kind_style);
        return paragraph(app, &event.at, bullet, &(voice.call)(tool, rest), Style::new(), width);
    }
    let (badge, color, detail) = event_words(event, Some(&worker.cwd));
    let mut rows = vec![vec![
        (clock(app, &event.at), dim()),
        (format!("  {badge:<12}"), style(color)),
        (format!("  {}", one_line(&detail)), Style::new()),
    ]];
    if event.kind == "check" && event.data["passed"] == false {
        let output = event.data["output"].as_str().unwrap_or("");
        let lines: Vec<&str> = output.trim().lines().collect();
        let skip = lines.len().saturating_sub(CHECK_LINES);
        for text in lines.into_iter().skip(skip) {
            rows.push(vec![(format!("            └ {}", one_line(text)), dim())]);
        }
    }
    rows
}

/// A worker: its task, then its events, newest last, scrolled up by `inside_scroll`, and a held
/// command under them. Says what it showed of that command.
fn worker_view(
    buf: &mut Buffer,
    area: Rect,
    app: &App,
    worker: &WorkerRow,
    now: i64,
) -> Option<(String, Sight)> {
    let name = &worker.name;
    let (glyph, glyph_style) = mark(name);
    let state = state_text(app, name, now);
    let title = vec![
        (format!("{glyph} "), glyph_style),
        (one_line(name), bold()),
        (format!(" · {}", model_name(worker.model.as_deref())), dim()),
        (" · ".to_owned(), dim()),
        (state.text, state.style),
        (format!(" · {}", usage_text(app, name)), dim()),
        (format!(" · worker of {}", one_line(&worker.supervisor)), dim()),
    ];
    let border = border_style(app.waits(name), false);
    let inside = card(buf, area, title, None, border);
    let width = usize::from(inside.width);
    let height = usize::from(inside.height);
    let task = app.task_of(worker);
    let head = match &task {
        Some(id) => {
            let prompt = app
                .tasks
                .iter()
                .find(|t| t.id == *id)
                .and_then(|t| t.prompt.trim().lines().next())
                .unwrap_or("");
            vec![
                (format!("task {id}"), bold()),
                (format!(" ─ \"{}\"", one_line(prompt)), Style::new()),
            ]
        }
        None => vec![("no task yet".to_owned(), dim())],
    };
    put(buf, inside, 0, &line(head, width));

    // A held command at the bottom, whole: what `a` answers is what shows.
    let held = app.approvals.iter().find(|a| a.worker == *name);
    let mut bottom: Vec<Pieces> = Vec::new();
    let mut command_rows = 0;
    if let Some(asked) = held {
        let why = match app.held.get(&asked.request_id) {
            Some(why) => format!("held: {}", one_line(why)),
            None => "waiting on your approval".to_owned(),
        };
        bottom.push(vec![(format!("⏸ wants to run · {why}"), amber())]);
        let command = request::one_row(asked, Some(&worker.cwd));
        let lines = request::wrap(&command, width);
        command_rows = lines.len();
        bottom.extend(lines.into_iter().map(|l| vec![(l, amber().patch(bold()))]));
    }
    let events: Vec<Pieces> = app
        .inside_events(name, task.as_deref())
        .into_iter()
        .flat_map(|e| event_rows(app, e, worker, width))
        .collect();
    // Rows for the events: the head and a blank row above, the held command below.
    let room = height.saturating_sub(2 + bottom.len());
    if events.is_empty() {
        put(
            buf,
            inside,
            2,
            &line(vec![("nothing has happened yet".into(), dim())], width),
        );
    }
    let last = events.len().saturating_sub(app.inside_scroll.min(events.len().saturating_sub(room)));
    let first = last.saturating_sub(room);
    for (row, pieces) in events[first..last].iter().enumerate() {
        put(buf, inside, (2 + row) as u16, &line(pieces.clone(), width));
    }
    if app.inside_scroll > 0 && last < events.len() {
        let more = format!("↓ {} newer", events.len() - last);
        let at = inside.x + inside.width.saturating_sub(columns(&more) as u16);
        buf.set_string(at, inside.y + 1, &more, dim());
    }
    // The held command takes the last rows; on a short screen its first rows go first.
    let top = height.saturating_sub(bottom.len());
    for (i, pieces) in bottom.iter().enumerate() {
        put(buf, inside, (top + i) as u16, &line(pieces.clone(), width));
    }
    let asked = held?;
    // Drawn last, over whatever was there: every row of it within the card shows.
    let shown = (0..command_rows).filter(|i| top + 1 + i < height).count();
    let sight = match shown {
        0 => Sight::Hidden,
        n if n == command_rows => Sight::Whole,
        _ => Sight::Cut,
    };
    Some((asked.request_id.clone(), sight))
}

/// An agent that is no worker: the asks to it, and those it made, each with where it is.
fn agent_view(buf: &mut Buffer, area: Rect, app: &App, name: &str, now: i64) {
    let (glyph, glyph_style) = mark(name);
    let model = app.peer_models.get(name).cloned();
    let mut title = vec![(format!("{glyph} "), glyph_style), (one_line(name), bold())];
    if let Some(model) = model {
        title.push((format!(" · {model}"), dim()));
    }
    let inside = card(buf, area, title, None, dim());
    let width = usize::from(inside.width);
    let mut rows: Vec<Pieces> = Vec::new();
    let ask_rows = |rows: &mut Vec<Pieces>, ask: &super::state::AskRow, other: String| {
        let age = layout::rough_age(now - ask.created_at.saturating_mul(1000));
        rows.push(vec![
            (other, bold()),
            (format!("  {} {age}", ask.state), Style::new()),
        ]);
        let (doing, doing_style) = ask_activity(ask);
        if !doing.is_empty() {
            rows.push(vec![(format!("  {doing}"), doing_style)]);
        }
        rows.push(vec![(format!("  \"{}\"", one_line(&ask.text)), dim())]);
    };
    let to: Vec<_> = app.asks.iter().filter(|a| a.to == name).collect();
    let from: Vec<_> = app.asks.iter().filter(|a| a.from == name).collect();
    rows.push(vec![(format!("asked of it · {}", to.len()), bold())]);
    for ask in to {
        ask_rows(&mut rows, ask, format!("← {}", one_line(&ask.from)));
    }
    rows.push(vec![(String::new(), dim())]);
    rows.push(vec![(format!("its asks · {}", from.len()), bold())]);
    for ask in from {
        ask_rows(&mut rows, ask, format!("→ {}", one_line(&ask.to)));
    }
    rows.push(vec![(String::new(), dim())]);
    rows.push(vec![(
        "an agent that is no worker: FleetOS sees its messages, not its session".to_owned(),
        dim(),
    )]);
    let skip = app.inside_scroll.min(rows.len().saturating_sub(1));
    for (row, pieces) in rows.into_iter().skip(skip).enumerate() {
        put(buf, inside, row as u16, &line(pieces, width));
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::KeyCode;

    use crate::top::draw::tests::{has, look, render};
    use crate::top::focus::tests::{two_supervisors, with_asks};
    use crate::top::state::tests::*;
    use serde_json::json;

    use crate::top::state::{Action, Mode, NodeId, View};

    #[test]
    fn enter_goes_inside_the_selected_worker_and_esc_comes_back() {
        let mut app = two_supervisors();
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!(app.inside, Some(NodeId::Worker("claude.fleetos.w1".into())));
        let frame = render(&app, 110, 24);
        has(&frame, "╭─ ✻ claude.fleetos.w1 · claude-sonnet-5-5 · ● busy 19m00s ·");
        has(&frame, "worker of human");
        has(&frame, "│ task task-lead-0001 ─ \"Prompt of task-lead-0001\"");
        has(&frame, "● Bash(cargo clippy)");
        // A failed check, with the end of its output under it.
        has(&frame, "check failed  1 test failed");
        has(&frame, "└ running 3 tests");
        has(&frame, "└ 1 test failed");
        has(&frame, "esc back · ↑↓ scroll · s steer · c cancel");
        assert!(!frame.contains("focus ·"), "{frame}");
        // The views and focus keys do nothing here.
        for key in [KeyCode::Char('g'), KeyCode::Char('f'), KeyCode::Char(']')] {
            press(&mut app, key, 0);
        }
        assert_eq!(app.inside, Some(NodeId::Worker("claude.fleetos.w1".into())));
        press(&mut app, KeyCode::Esc, 0);
        assert_eq!(app.inside, None);
        assert_eq!(app.focus.as_deref(), Some("human"));
        assert_eq!(app.selected, Some(NodeId::Worker("claude.fleetos.w1".into())));
    }

    #[test]
    fn each_agent_reads_as_its_own_interface_with_its_narration_whole() {
        use crate::top::state::FeedEvent;
        let said = |worker: &str, seq: i64, kind: &str, data: serde_json::Value| FeedEvent {
            seq,
            task: None,
            worker: worker.into(),
            kind: kind.into(),
            data,
            model: None,
            at: at(600),
        };
        let long = "I found the flicker: the form re-mounts on every poll because its key is the \
                    fetch time. Keying it by the report id keeps it mounted, so I am changing that \
                    and adding a test that polls twice.";
        let app = two_supervisors();
        let rows = |worker: &str| {
            let w = app.worker("claude.fleetos.w1").cloned().expect("worker");
            let w = crate::top::state::WorkerRow { name: worker.into(), ..w };
            let events = [
                said(worker, 1, "said", json!({ "text": long })),
                said(worker, 2, "tool", json!({ "name": "Bash", "detail": "{\"command\":\"pnpm test\"}" })),
            ];
            events
                .iter()
                .flat_map(|e| super::event_rows(&app, e, &w, 80))
                .map(|r| r.into_iter().map(|(t, _)| t).collect::<String>())
                .collect::<Vec<_>>()
        };
        let claude = rows("claude.p.w1");
        assert!(claude[0].contains("● I found the flicker"), "{claude:?}");
        // The whole of it, wrapped, nothing cut.
        assert!(claude.iter().any(|r| r.contains("polls twice.")), "{claude:?}");
        assert!(claude.last().expect("row").contains("● Bash(pnpm test)"), "{claude:?}");
        let codex = rows("codex.p.w1");
        assert!(codex[0].contains("• I found the flicker"), "{codex:?}");
        assert!(codex.last().expect("row").contains("• Ran pnpm test"), "{codex:?}");
        let agy = rows("agy.p.w1");
        assert!(agy.last().expect("row").contains("● Ran pnpm test"), "{agy:?}");
        let pi = rows("pi.p.w1");
        assert!(pi.last().expect("row").contains("π Bash pnpm test"), "{pi:?}");
    }

    #[test]
    fn s_steers_the_running_task_and_the_arrows_scroll() {
        let mut app = two_supervisors();
        press(&mut app, KeyCode::Enter, 0);
        press(&mut app, KeyCode::Char('s'), 0);
        assert!(matches!(app.mode, Mode::Steer { .. }), "{:?}", app.mode);
        has(&render(&app, 110, 24), "tell claude.fleetos.w1 (enter sends, esc):");
        for c in "run clippy".chars() {
            press(&mut app, KeyCode::Char(c), 0);
        }
        assert_eq!(
            press(&mut app, KeyCode::Enter, 0),
            Some(Action::Steer {
                task: "task-lead-0001".into(),
                text: "run clippy".into()
            })
        );
        // Up shows older events, and says how many newer ones are below.
        let short = |app: &crate::top::state::App| render(app, 110, 8);
        has(&short(&app), "Bash(cargo clippy)");
        for _ in 0..4 {
            press(&mut app, KeyCode::Up, 0);
        }
        let up = short(&app);
        assert!(!up.contains("Bash(cargo clippy)"), "{up}");
        has(&up, "newer");
        for _ in 0..4 {
            press(&mut app, KeyCode::Down, 0);
        }
        has(&short(&app), "Bash(cargo clippy)");
    }

    #[test]
    fn a_held_command_shows_whole_at_the_bottom_and_a_answers_it() {
        let mut app = two_supervisors();
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Right, 0);
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!(app.inside, Some(NodeId::Worker("codex.fleetos.w1".into())));
        let frame = look(&mut app, 110, 20);
        let rows: Vec<&str> = frame.lines().collect();
        let held = rows.iter().position(|l| l.contains("⏸ wants to run · held:")).expect("held");
        assert!(rows[held + 1].contains("│ git push origin main"), "{frame}");
        let answer = press(&mut app, KeyCode::Char('a'), 10_000);
        assert!(matches!(answer, Some(Action::Approve { allow: true, .. })), "{answer:?}");
    }

    #[test]
    fn inside_an_agent_that_is_no_worker_shows_its_asks() {
        let mut app = with_asks();
        press(&mut app, KeyCode::Esc, 0);
        press(&mut app, KeyCode::Char('k'), 0);
        assert_eq!(app.view, View::Asks);
        // The asks view lists the newest first: codex@@vps, then agy.fv.1.
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!(app.inside, Some(NodeId::Supervisor("agy.fv.1".into())));
        let frame = render(&app, 110, 20);
        has(&frame, "╭─ ▲ agy.fv.1 ─");
        has(&frame, "│ asked of it · 1");
        has(&frame, "│ ← human  read 4m");
        has(&frame, "│   quiet 12s · Read: laws.md");
        has(&frame, "│   \"Review the laws\"");
        has(&frame, "│ its asks · 0");
        // A poll does not move the selection off an agent no view lists.
        let update = crate::top::state::Update {
            workers: app.workers.clone(),
            asks: app.asks.clone(),
            ..Default::default()
        };
        app.apply(update, 0);
        assert_eq!(app.selected, Some(NodeId::Supervisor("agy.fv.1".into())));
        press(&mut app, KeyCode::Esc, 0);
        assert_eq!((app.inside.as_ref(), app.view), (None, View::Asks));
    }
}
