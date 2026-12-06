//! Drawing `fleetos top` focused on one supervisor: the header, its subtree as one graph (the
//! supervisor, its workers, and the agents they asked), a panel on the selected node, and the
//! line of keys.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::draw::{
    CARD_MAX, CARD_MIN, Face, amber, ask_activity, bold, border_style, card, clock, columns, dim, footer, header, line, paint_graph, put, state_text, style, usage_text,
    with_cwd,
};
use super::layout;
use super::request::{self, Seen};
use super::state::{App, FocusTree, NodeId, TaskRow, WorkerRow};
use crate::events::{self, fit, model_name, one_line};

/// A task id's last characters tell tasks apart; its first ones are the time it was made.
const SHORT_ID: usize = 8;
/// The narrowest screen with room for the panel beside the graph.
const PANEL_MIN: u16 = 44;
/// The panel's rows under a narrow graph at the least, so a held command, its second line,
/// shows.
const PANEL_ROWS_MIN: u16 = 4;
const PANEL_MAX: u16 = 60;
/// The widest a focused card gets, narrower than the graph view's, as the panel takes room.
const FOCUS_CARD_MAX: usize = 32;
const SIDE_BY_SIDE: u16 = 100;
/// Most recent events the panel lists.
const RECENT: usize = 12;

type Pieces = Vec<(String, Style)>;

/// The focused graph, laid out, with what each card shows.
fn graph(app: &App, focus: &FocusTree, now: i64) -> layout::Graph {
    let width = |node: usize| {
        // `╭─ ✻ name ─╮` takes the name and seven more.
        let title = columns(focus.tree.nodes[node].id.name()) + 9;
        let face = face(app, focus, node, now);
        face.lines
            .iter()
            .map(|(text, _)| columns(text) + 4)
            .fold(title, usize::max)
            .clamp(CARD_MIN, FOCUS_CARD_MAX.min(CARD_MAX))
    };
    let mut graph = layout::graph(&focus.tree, &app.focus_collapsed, width, &[]);
    // An asked agent hangs from whoever asked it by a hollow arrow.
    for p in graph.places.iter().filter(|p| focus.asked.contains(&p.node)) {
        let arrow = (p.middle(), p.y.wrapping_sub(1));
        for cell in &mut graph.solid {
            if (cell.0, cell.1) == arrow && cell.2 == '▼' {
                cell.2 = '▽';
            }
        }
    }
    graph
}

/// What one card of the focused graph shows.
fn face(app: &App, focus: &FocusTree, node: usize, now: i64) -> Face {
    let id = &focus.tree.nodes[node].id;
    let name = id.name();
    let selected = app.selected.as_ref() == Some(id);
    let fold = if app.focus_collapsed.contains(id) { "▸ " } else { "" };
    let title = format!("{fold}{}", one_line(name));
    if focus.asked.contains(&node) {
        let asks = app.asks_to(name);
        let lines = match asks.first() {
            Some(ask) => {
                let age = layout::rough_age(now - ask.created_at.saturating_mul(1000));
                let waiting = matches!(ask.state.as_str(), "queued" | "delivered");
                let state_style = if waiting { amber() } else { Style::new() };
                let (doing, doing_style) = ask_activity(ask);
                let doing = if doing.is_empty() { "no activity yet".into() } else { doing };
                let more = match asks.len() {
                    1 => String::new(),
                    n => format!(" · {n} asks"),
                };
                [
                    (format!("asked · {} {age}", ask.state), state_style),
                    (doing, doing_style.patch(Style::new())),
                    (format!("by {}{more}", one_line(&ask.from)), dim()),
                ]
            }
            None => [
                ("asked".into(), dim()),
                (String::new(), dim()),
                (String::new(), dim()),
            ],
        };
        return Face {
            title,
            border: border_style(false, selected),
            lines,
            total: String::new(),
        };
    }
    let NodeId::Worker(worker_name) = id else {
        let sum = app.rollup(app.tree.find(id).unwrap_or(0));
        let asks = app.asks.iter().filter(|a| a.from == name).count();
        let role = match app.full(name) {
            true => ("supervisor · full".into(), amber()),
            false => ("supervisor".into(), dim()),
        };
        let asked = match asks {
            0 => sum.summary(),
            n => format!("{} · {n} asks open", sum.summary()),
        };
        let model = app.supervisor_model(name).unwrap_or_default();
        return Face {
            title,
            border: border_style(false, selected),
            lines: [role, (asked, Style::new()), (model, dim())],
            total: String::new(),
        };
    };
    let Some(worker) = app.worker(worker_name) else {
        return Face {
            title,
            border: border_style(false, selected),
            lines: Default::default(),
            total: String::new(),
        };
    };
    let state = state_text(app, worker_name, now);
    let doing = match app.approvals.iter().find(|a| a.worker == *worker_name) {
        Some(request) => (
            request::one_row(request, Some(&worker.cwd)),
            amber().patch(bold()),
        ),
        None => {
            let task = app.task_of(worker);
            let mut tool = tool_line(app, worker, task.as_deref());
            tool.remove(0);
            tool.pop().unwrap_or_default()
        }
    };
    // What the daemon's limits say of it goes before the model, which the panel has too.
    let who = app
        .limit_tags(worker)
        .unwrap_or_else(|| model_name(worker.model.as_deref()));
    let usage = format!("{who} · {}", usage_text(app, worker_name));
    let exited = worker.state == "exited";
    let fade = |s: Style| if exited { s.patch(dim()) } else { s };
    Face {
        title,
        border: border_style(app.waits(worker_name), selected),
        lines: [
            (state.text, fade(state.style)),
            (doing.0, fade(doing.1)),
            (usage, dim()),
        ],
        total: state.total.unwrap_or_default(),
    }
}

/// The panel's rows, and where a held command is in them: its request and its rows.
type Held = Option<(String, std::ops::Range<usize>)>;

fn panel_rows(app: &App, width: usize, now: i64) -> (Vec<Pieces>, Held) {
    let Some(id) = app.selected.clone() else {
        return (vec![vec![("nothing selected".into(), dim())]], None);
    };
    let name = id.name();
    let mut rows: Vec<Pieces> = Vec::new();
    let mut seen = None;
    if let Some(worker) = app.selected_worker() {
        let [first, second, third, fourth] = card_lines(app, worker, width, now);
        rows.push(first);
        // A held command takes as many rows as it needs: what the panel shows of them decides
        // whether `a` may answer it.
        match app.approvals.iter().find(|a| a.worker == worker.name) {
            Some(asked) => {
                let command = request::one_row(asked, Some(&worker.cwd));
                let lines = request::wrap(&command, width);
                let at = rows.len();
                seen = Some((asked.request_id.clone(), at..at + lines.len()));
                rows.extend(lines.into_iter().map(|l| vec![(l, amber().patch(bold()))]));
            }
            None => rows.push(second),
        }
        rows.push(third);
        rows.push(fourth);
        rows.push(vec![(String::new(), dim())]);
        rows.push(vec![("recent".into(), bold())]);
        let recent: Vec<_> = app
            .focus_activity()
            .into_iter()
            .filter(|e| e.worker == worker.name)
            .collect();
        if recent.is_empty() {
            rows.push(vec![("nothing has happened yet".into(), dim())]);
        }
        let skip = recent.len().saturating_sub(RECENT);
        for event in recent.into_iter().skip(skip) {
            let data = with_cwd(event, Some(worker.cwd.as_str()));
            let (badge, color, detail) = events::describe(&event.kind, &data);
            let mut row = vec![
                (format!("{} ", clock(app, &event.at)), dim()),
                (format!("{} ", badge.trim()), style(color)),
                (one_line(&detail), Style::new()),
            ];
            // An event from before the worker changed model says which one it ran.
            if let Some(model) = event.model.as_deref().filter(|m| Some(*m) != worker.model.as_deref()) {
                row.push((format!(" · {}", model_name(Some(model))), dim()));
            }
            rows.push(row);
        }
        return (rows, seen);
    }
    let asks = app.asks_to(name);
    if !asks.is_empty() {
        for ask in asks {
            let age = layout::rough_age(now - ask.created_at.saturating_mul(1000));
            let (doing, doing_style) = ask_activity(ask);
            rows.push(vec![
                (format!("from {} ", one_line(&ask.from)), bold()),
                (format!("· {} {age}", ask.state), Style::new()),
            ]);
            if !doing.is_empty() {
                rows.push(vec![(doing, doing_style)]);
            }
            rows.push(vec![(format!("\"{}\"", one_line(&ask.text)), dim())]);
        }
        return (rows, seen);
    }
    // The supervisor at the top.
    let (live, waiting, tokens) = app.totals();
    rows.push(vec![(
        format!("{live} workers live · {waiting} waiting on you · {} tokens", layout::tokens(tokens)),
        Style::new(),
    )]);
    let mine: Vec<_> = app.asks.iter().filter(|a| a.from == name).collect();
    if mine.is_empty() {
        rows.push(vec![("no open asks".into(), dim())]);
    }
    for ask in mine {
        let (doing, doing_style) = ask_activity(ask);
        rows.push(vec![
            (format!("→ {} ", one_line(&ask.to)), bold()),
            (format!("{} ", ask.state), Style::new()),
            (doing, doing_style),
        ]);
    }
    (rows, seen)
}

/// The rows of the main part: the graph's, or the panel's when it is beside the graph and
/// longer.
fn main_height(app: &App, width: u16, now: i64) -> u16 {
    let Some(focus) = app.focus_tree() else {
        return 3;
    };
    let graph = graph(app, &focus, now).height;
    let panel = panel_rows(app, panel_width(width), now).0.len();
    let rows = if width >= SIDE_BY_SIDE {
        graph.max(panel) + 2
    } else {
        graph + 2 + panel + 2
    };
    u16::try_from(rows).unwrap_or(u16::MAX)
}

/// The panel's columns beside the graph: a third of the screen, within bounds.
fn panel_outer(width: u16) -> u16 {
    (width / 3).clamp(PANEL_MIN, PANEL_MAX)
}

fn panel_width(width: u16) -> usize {
    let outer = if width >= SIDE_BY_SIDE { panel_outer(width) } else { width };
    usize::from(outer.saturating_sub(4))
}

/// How tall the focused frame is when nothing has to be cut or scrolled.
pub fn natural_height(app: &App, width: u16, now: i64) -> u16 {
    (layout::HEADER_HEIGHT + 1).saturating_add(main_height(app, width, now))
}

pub fn draw(buf: &mut Buffer, area: Rect, app: &App, now: i64, seen: &mut Seen) {
    let heights = layout::heights(area.height, main_height(app, area.width, now), false, 0);
    let mut y = area.y;
    let mut next = |height: u16| {
        let part = Rect { y, height, ..area };
        y += height;
        part
    };
    header(buf, next(heights.header), app);
    let main = next(heights.main);
    if main.height > 0 {
        let (graph_area, panel_area) = if area.width >= SIDE_BY_SIDE {
            let left = Rect {
                width: main.width - panel_outer(area.width),
                ..main
            };
            let right = Rect {
                x: main.x + left.width,
                width: panel_outer(area.width),
                ..main
            };
            (left, right)
        } else {
            let panel = panel_rows(app, panel_width(area.width), now).0.len() as u16 + 2;
            let panel = panel
                .min((main.height / 2).max(PANEL_ROWS_MIN))
                .min(main.height);
            let top = Rect {
                height: main.height - panel,
                ..main
            };
            let bottom = Rect {
                y: main.y + top.height,
                height: panel,
                ..main
            };
            (top, bottom)
        };
        graph_card(buf, graph_area, app, now);
        if let Some(s) = panel_card(buf, panel_area, app, now) {
            seen.extend(Some(s));
        }
    }
    footer(buf, next(heights.footer), app, now);
}

fn graph_card(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    if area.height == 0 {
        return;
    }
    let title = vec![("focus · ▼ supervises  ▽ asked".to_owned(), bold())];
    let inside = card(buf, area, title, None, dim());
    let Some(focus) = app.focus_tree() else {
        return;
    };
    let graph = graph(app, &focus, now);
    let face = |node: usize| face(app, &focus, node, now);
    paint_graph(buf, inside, &focus.tree, &graph, app.selected.as_ref(), &face);
}

/// The selected node in full: a worker's task, tool, check, usage and recent events; an asked
/// agent's asks; the supervisor's totals and asks.
fn panel_card(
    buf: &mut Buffer,
    area: Rect,
    app: &App,
    now: i64,
) -> Option<(String, request::Sight)> {
    if area.height == 0 {
        return None;
    }
    let name = app.selected.as_ref().map(NodeId::name).unwrap_or("");
    let (glyph, glyph_style) = super::draw::mark(name);
    let title = vec![(format!("{glyph} "), glyph_style), (one_line(name), bold())];
    let border = border_style(app.waits(name), false);
    let inside = card(buf, area, title, None, border);
    let width = usize::from(inside.width);
    let (rows, held) = panel_rows(app, width, now);
    for (row, pieces) in rows.into_iter().enumerate() {
        put(buf, inside, row as u16, &line(pieces, width));
    }
    // Whole only when every row of the command is on the screen.
    let (id, at) = held?;
    let shown = at.clone().filter(|row| *row < usize::from(inside.height)).count();
    let sight = match shown {
        0 => request::Sight::Hidden,
        n if n == at.len() => request::Sight::Whole,
        _ => request::Sight::Cut,
    };
    Some((id, sight))
}

/// The four lines of a worker's card.
fn card_lines(app: &App, worker: &WorkerRow, width: usize, now: i64) -> [Pieces; 4] {
    let task = app.task_of(worker);
    let row = task
        .as_ref()
        .and_then(|id| app.tasks.iter().find(|t| t.id == *id));
    let state = state_text(app, &worker.name, now);
    let said = match &task {
        Some(id) => {
            let skip = id.chars().count().saturating_sub(SHORT_ID);
            let short: String = id.chars().skip(skip).collect();
            let prompt = row
                .and_then(|t| t.prompt.trim().lines().next())
                .unwrap_or("");
            format!("  task {short} {}", one_line(prompt))
        }
        None => "  no task yet".to_owned(),
    };
    // The total goes in only where the task's id still shows after it.
    let taken = columns(&state.text) + "  task ".len() + SHORT_ID;
    let total = state
        .total
        .filter(|t| taken + columns(t) <= width)
        .unwrap_or_default();
    let first = vec![
        (state.text, state.style),
        (total, dim()),
        (said, Style::new()),
    ];
    let [second, third] = match app.approvals.iter().find(|a| a.worker == worker.name) {
        // What it wants to do, and why that is yours to answer.
        Some(request) => {
            let why = match app.held.get(&request.request_id) {
                Some(why) => format!("held: {}", one_line(why)),
                None => "waiting on your approval".to_owned(),
            };
            [
                vec![(
                    request::one_row(request, Some(&worker.cwd)),
                    amber().patch(bold()),
                )],
                vec![(why, amber())],
            ]
        }
        None => [
            tool_line(app, worker, task.as_deref()),
            check_line(app, worker, row, width),
        ],
    };
    let branch = worker
        .branch
        .as_deref()
        .map_or_else(|| "no worktree".to_owned(), one_line);
    let mut fourth = vec![(usage_text(app, &worker.name), Style::new())];
    if let Some(tags) = app.limit_tags(worker) {
        fourth.push((format!(" · {tags}"), Style::new()));
    }
    fourth.push((format!(" · {branch}"), dim()));
    [first, second, third, fourth]
}

fn tool_line(app: &App, worker: &WorkerRow, task: Option<&str>) -> Pieces {
    let latest = task.and_then(|task| app.latest_tool(&worker.name, task));
    let call = match latest {
        Some(event) => {
            let data = with_cwd(event, Some(&worker.cwd));
            let (_, _, detail) = events::describe(&event.kind, &data);
            (one_line(&detail), Style::new())
        }
        None => ("no tool call yet".to_owned(), dim()),
    };
    vec![("now ".to_owned(), dim()), call]
}

/// The done check's command and how it last went. A long command gives way to the result.
fn check_line(app: &App, worker: &WorkerRow, task: Option<&TaskRow>, width: usize) -> Pieces {
    let Some((task, command)) = task.and_then(|t| Some((t, t.check.as_deref()?))) else {
        return vec![("no done check".to_owned(), dim())];
    };
    let last = app
        .history
        .get(&worker.name)
        .and_then(|h| h.check.as_ref())
        .filter(|(of, _)| *of == task.id);
    let (result, color) = match last {
        Some((_, Some(data))) => {
            let (badge, color, detail) = events::describe("check", data);
            let badge = badge.trim_start_matches("check ");
            (format!("{badge}: {}", one_line(&detail)), style(color))
        }
        Some((_, None)) => ("running".to_owned(), Style::new()),
        None => ("not run".to_owned(), dim()),
    };
    // `check ` and ` · ` take nine columns.
    let room = width.saturating_sub(9 + columns(&result)).max(width / 3);
    let (command, _, _) = fit(&one_line(command), room);
    vec![
        ("check ".to_owned(), dim()),
        (command, Style::new()),
        (" · ".to_owned(), dim()),
        (result, color),
    ]
}

#[cfg(test)]
pub(super) mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;
    use ratatui::style::Modifier;
    use serde_json::json;

    use super::*;
    use crate::top::draw::tests::{has, now, render, scene};
    use crate::top::draw::{self, text_of};
    use crate::top::state::tests::*;
    use crate::top::state::{Action, Update};

    /// The draw tests' scene with a done check on the lead's task, its branch and tool calls,
    /// and a second supervisor with one worker.
    pub(in crate::top) fn two_supervisors() -> App {
        let mut app = scene();
        app.workers[0].branch = Some("fleetos/claude.fleetos.w1".into());
        let mut workers = app.workers.clone();
        workers.push(running(
            worker("agy.site.w1", "claude.site.1", 3),
            "task-site-0003",
            "busy",
        ));
        let mut tasks = app.tasks.clone();
        tasks[0].check = Some("cargo test --workspace".into());
        let check = |seq, passed: bool, output: &str| {
            let mut check = event(
                seq,
                1000,
                "claude.fleetos.w1",
                "task-lead-0001",
                "check",
                json!({ "passed": passed, "output": output }),
            );
            // Recorded before the lead's model changed to the one its card shows.
            check.model = Some("claude-asked-5".into());
            check
        };
        let tool = |seq, secs, worker: &str, task: &str, command: &str| {
            let detail = json!({ "command": command }).to_string();
            let data = json!({ "name": "Bash", "detail": detail });
            let mut call = event(seq, secs, worker, task, "tool", data);
            call.model = Some("claude-sonnet-5-5".into());
            call
        };
        app.apply(
            Update {
                workers,
                limits: None,
                stats: None,
                peers: Vec::new(),
                approvals: app.approvals.clone(),
                tasks: Some(tasks),
                events: vec![check(20, false, "running 3 tests\n1 test failed")],
                tools: vec![
                    tool(11, 950, "claude.fleetos.w1", "task-lead-0001", "cargo build"),
                    tool(
                        21,
                        1100,
                        "claude.fleetos.w1",
                        "task-lead-0001",
                        "cargo clippy",
                    ),
                    tool(22, 1101, "agy.site.w1", "task-site-0003", "npm run deploy"),
                ],
                watched: None,
                asks: Vec::new(),
            },
            0,
        );
        app.selected = Some(NodeId::Worker("claude.fleetos.w1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        app
    }

    fn whole(app: &App, width: u16) -> String {
        render(app, width, draw::natural_height(app, width, now()))
    }

    /// Two asks: the supervisor's to an agent that is no worker, and a worker's to another.
    pub(in crate::top) fn with_asks() -> App {
        use crate::top::state::{Answering, AskRow};
        let mut app = two_supervisors();
        app.asks = vec![
            AskRow {
                id: "a2".into(),
                from: "claude.fleetos.w1".into(),
                to: "codex@@vps".into(),
                state: "delivered".into(),
                text: "Check the build".into(),
                created_at: ms(1200 - 20) / 1000,
                progress: None,
                answering: None,
            },
            AskRow {
                id: "a1".into(),
                from: "human".into(),
                to: "agy.fv.1".into(),
                state: "read".into(),
                text: "Review the laws".into(),
                created_at: ms(1200 - 252) / 1000,
                progress: None,
                answering: Some(Answering {
                    for_s: 240,
                    quiet_s: Some(12),
                    doing: Some("Read: laws.md".into()),
                }),
            },
        ];
        app
    }

    #[test]
    fn the_focused_frame_is_one_graph_with_a_panel_on_the_selection() {
        let mut app = with_asks();
        let frame = whole(&app, 200);
        has(&frame, "╭─ FleetOS ─ mac ─ focus: • human · 1 of 2 ─");
        has(&frame, "3 workers live · 1 waiting on you · 45.0k tokens");
        has(&frame, "╭─ focus · ▼ supervises  ▽ asked ─");
        // The supervisor at the top, the selected worker under it, its workers and the agent
        // it asked under that.
        has(&frame, "╭─ • human ─");
        has(&frame, "╭› ✻ claude.fleetos.w1 ─");
        has(&frame, "│ Bash cargo clippy ");
        has(&frame, "╭─ ◆ codex.fleetos.w1 ─");
        has(&frame, "│ git push origin main ");
        has(&frame, "╭─ • codex@@vps ─");
        has(&frame, "│ asked · delivered 20s");
        has(&frame, "│ by claude.fleetos.w1");
        let rows: Vec<&str> = frame.lines().collect();
        let lead = rows.iter().position(|l| l.contains("╭› ✻ claude.fleetos.w1")).expect("lead");
        let asked = rows.iter().position(|l| l.contains("• codex@@vps")).expect("asked");
        assert!(lead < asked, "{frame}");
        assert!(rows[asked - 1].contains('▽'), "{frame}");
        // The panel: the selected worker in full, and its recent events.
        has(&frame, "╭─ ✻ claude.fleetos.w1 ─");
        has(&frame, "│ now Bash cargo clippy");
        has(&frame, "│ 40.0k · fleetos/claude.fleetos.w1");
        has(&frame, "│ recent");
        has(&frame, "│ 10:18:20 tool Bash cargo clippy");
        // An event from before the model changed names the model it ran.
        has(&frame, "check failed 1 test failed · claude-asked-5");
        // Only this supervisor's subtree.
        assert!(!frame.contains("agy.site.w1"), "{frame}");
        assert!(!frame.contains("npm run deploy"), "{frame}");
        assert!(!frame.contains("who supervises whom"), "{frame}");
        has(&frame, "←↑↓→ move · enter inside · space fold · a allow · d deny · n note");
        assert!(frame.lines().all(|l| columns(l) <= 200), "{frame}");
        // Narrower than the graph: it pans so the selected card shows whole.
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Right, 0);
        press(&mut app, KeyCode::Right, 0);
        let narrow = whole(&app, 120);
        has(&narrow, "╭› • codex@@vps ─");
        has(&narrow, "│ asked · delivered 20s");
        assert!(narrow.lines().all(|l| columns(l) <= 120), "{narrow}");
    }

    #[test]
    fn the_supervisor_and_an_asked_agent_have_their_own_panel() {
        let mut app = with_asks();
        press(&mut app, KeyCode::Up, 0);
        let frame = whole(&app, 160);
        has(&frame, "╭› • human ─");
        has(&frame, "│ 3 workers, 1 waiting ·");
        has(&frame, "│ → agy.fv.1 read quiet 12s · Read: laws.md");
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Right, 0);
        let frame = whole(&app, 160);
        has(&frame, "╭› ▲ agy.fv.1 ─");
        has(&frame, "│ from human · read 4m");
        has(&frame, "│ quiet 12s · Read: laws.md");
        has(&frame, "│ \"Review the laws\"");
    }

    #[test]
    fn on_a_narrow_screen_the_panel_goes_under_the_graph() {
        let app = with_asks();
        let frame = whole(&app, 80);
        assert!(frame.lines().all(|l| columns(l) <= 80), "{frame}");
        let rows: Vec<&str> = frame.lines().collect();
        let graph_end = rows.iter().rposition(|l| l.starts_with("╰─")).expect("cards");
        let panel = rows
            .iter()
            .position(|l| l.starts_with("╭─ ✻ claude.fleetos.w1 ─"))
            .expect("panel");
        assert!(panel > 4 && panel <= graph_end, "{frame}");
        has(&frame, "│ check cargo test --workspace · failed: 1 test failed");
    }

    #[test]
    fn a_held_request_is_answered_from_the_panel_that_shows_it() {
        let mut app = with_asks();
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Right, 0);
        assert_eq!(app.selected, Some(NodeId::Worker("codex.fleetos.w1".into())));
        let frame = draw::tests::look(&mut app, 120, 40);
        has(&frame, "╭─ ◆ codex.fleetos.w1 ─");
        has(&frame, "│ held: matched hold rule: git push");
        let answer = press(&mut app, KeyCode::Char('a'), 10_000);
        assert!(
            matches!(answer, Some(Action::Approve { allow: true, .. })),
            "{answer:?}"
        );
    }

    #[test]
    fn switching_shows_the_other_subtree_and_esc_everything() {
        let mut app = two_supervisors();
        press(&mut app, KeyCode::Char(']'), 0);
        let frame = whole(&app, 120);
        has(&frame, "focus: ✻ claude.site.1 · unknown · 2 of 2");
        has(&frame, "╭› ▲ agy.site.w1 ─");
        has(&frame, "│ now Bash npm run deploy");
        assert!(!frame.contains("fleetos.w1"), "{frame}");
        press(&mut app, KeyCode::Esc, 0);
        let frame = whole(&app, 120);
        has(&frame, "╭─ tree · who supervises whom ─");
        assert!(!frame.contains("focus: "), "{frame}");
    }

    #[test]
    fn space_folds_a_branch_and_any_size_draws() {
        let mut app = chain();
        let open = whole(&app, 160);
        has(&open, "╭─ ✻ claude.deep.w3 ─");
        press(&mut app, KeyCode::Char(' '), 0);
        let folded = whole(&app, 160);
        has(&folded, "╭› ✻ ▸ claude.deep.w1 ─");
        assert!(!folded.contains("claude.deep.w3"), "{folded}");
        let mut app = with_asks();
        for key in [KeyCode::Down, KeyCode::Right, KeyCode::Right] {
            press(&mut app, key, 0);
            for width in [0, 1, 5, 12, 24, 40, 60, 99, 100, 106, 160] {
                for height in [0, 1, 4, 8, 14, 30] {
                    render(&app, width, height);
                }
            }
        }
    }

    #[test]
    fn an_exited_worker_is_dim() {
        let mut app = chain();
        // Exited workers show once asked for.
        press(&mut app, KeyCode::Char('e'), 0);
        let mut terminal = Terminal::new(TestBackend::new(160, 60)).expect("terminal");
        terminal
            .draw(|f| {
                draw::draw(f, &app, now());
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let text = text_of(buf);
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("○ exited"))
            .expect("exited card");
        let x = columns(&line[..line.find("○ exited").expect("state")]) as u16;
        assert!(buf[(x, y as u16)].modifier.contains(Modifier::DIM), "{text}");
    }


    /// human -> w1 -> w2 -> w3, as when each worker spawns the next, with `w4` under the first
    /// exited before `w5` was spawned there.
    fn chain() -> App {
        let mut gone = worker("claude.deep.w4", "claude.deep.w1", 3);
        gone.state = "exited".into();
        let mut app = app(
            vec![
                worker("claude.deep.w1", "human", 0),
                worker("claude.deep.w2", "claude.deep.w1", 1),
                worker("claude.deep.w3", "claude.deep.w2", 2),
                gone,
                worker("claude.deep.w5", "claude.deep.w1", 4),
            ],
            Vec::new(),
        );
        app.selected = Some(NodeId::Worker("claude.deep.w1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        app
    }


}
