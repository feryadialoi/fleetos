//! Drawing `fleetos top`: a header card, the tree, graph or timeline card, the approval card, the
//! detail card and a line of keys.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Widget};
use serde_json::json;
use time::OffsetDateTime;

use super::focus;
use super::layout::{self, CARD_HEIGHT, Handed};
use super::request::{self, Row, Seen, Sight};
use super::state::{
    App, AskRow, FeedEvent, Link, Mode, NodeId, Phase, Shown, View, WINDOW_MS, millis,
};
use crate::events::{self, fit, model_name, one_line};

/// Event lines the open detail card asks for.
const DETAIL_LINES: usize = 8;
/// The graph's narrowest and widest cards.
pub(super) const CARD_MIN: usize = 24;
pub(super) const CARD_MAX: usize = 40;
/// Columns of a tree row's state, `⏸ waiting on you 12m05s`.
const STATE_WIDTH: usize = 23;
const TOKENS_WIDTH: usize = 7;
/// The widest the tree's model column gets, and what it keeps when names ask for more.
const MODEL_MAX: usize = 24;
const MODEL_MIN: usize = 10;

pub(super) fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

pub(super) fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

pub(super) fn amber() -> Style {
    Style::new().fg(Color::Yellow)
}

/// The terminal style of one of the event feed's colors.
pub(super) fn style(color: events::Color) -> Style {
    match color {
        events::Color::Plain => Style::new(),
        events::Color::Green => Style::new().fg(Color::Green),
        events::Color::Amber => amber(),
        events::Color::Red => Style::new().fg(Color::Red),
        events::Color::Dim => dim(),
        events::Color::Kind(n) => Style::new().fg(Color::Indexed(n)),
    }
}

/// An agent's mark and its style, from the event feed's table.
pub(super) fn mark(name: &str) -> (&'static str, Style) {
    let (mark, color) = events::agent(name);
    (mark, style(color))
}

fn state_style(shown: Shown) -> Style {
    match shown {
        Shown::Busy | Shown::Done => Style::new().fg(Color::Green),
        Shown::Checking => Style::new().fg(Color::Cyan),
        Shown::Waiting => amber(),
        Shown::Starting | Shown::Idle => Style::new(),
        Shown::Exited => dim(),
    }
}

pub(super) fn columns(text: &str) -> usize {
    Span::raw(text).width()
}

/// `text` cut to `width` columns, with `…` when something was left out.
pub(super) fn cut(text: &str, width: usize) -> String {
    fit(text, width).0
}

/// `pieces` cut to `width` columns together.
pub(super) fn line(pieces: Vec<(String, Style)>, width: usize) -> Line<'static> {
    let mut left = width;
    let mut spans = Vec::new();
    for (text, style) in pieces {
        let (text, used, whole) = fit(&text, left);
        spans.push(Span::styled(text, style));
        if !whole {
            break;
        }
        left -= used;
    }
    Line::from(spans)
}

/// A box with rounded corners; `title` and `right` sit in its top border. Returns the inside,
/// one column in from the sides.
pub(super) fn card(
    buf: &mut Buffer,
    area: Rect,
    title: Vec<(String, Style)>,
    right: Option<(String, Style)>,
    border: Style,
) -> Rect {
    // `╭─ title ─╮`: the corners and a dash and a space at each end of a title.
    let room = usize::from(area.width).saturating_sub(6);
    let wanted: usize = title.iter().map(|(t, _)| columns(t)).sum();
    let right = right.map(|(text, style)| {
        // The title keeps its columns first, but the right one gets at least a third.
        let left = room.saturating_sub(wanted + 4).max(room / 3);
        (cut(&text, left), style)
    });
    let taken = right.as_ref().map_or(0, |(t, _)| columns(t) + 4);
    let mut spans = line(title, room.saturating_sub(taken)).spans;
    spans.insert(0, Span::styled("─ ", border));
    spans.push(Span::raw(" "));
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title_top(Line::from(spans));
    if let Some((text, style)) = right.filter(|(t, _)| columns(t) > 1) {
        block = block.title_top(
            Line::from(vec![
                Span::raw(" "),
                Span::styled(text, style),
                Span::styled(" ─", border),
            ])
            .alignment(Alignment::Right),
        );
    }
    let inside = block.inner(area);
    block.render(area, buf);
    Rect {
        x: inside.x + 1.min(inside.width),
        width: inside.width.saturating_sub(2),
        ..inside
    }
}

pub(super) fn put(buf: &mut Buffer, area: Rect, row: u16, text: &Line) {
    if row < area.height {
        buf.set_line(area.x, area.y + row, text, area.width);
    }
}

/// How tall the whole frame is at `width` columns when nothing has to be cut or scrolled.
pub fn natural_height(app: &App, width: u16, now: i64) -> u16 {
    if app.focus.is_some() {
        return focus::natural_height(app, width, now);
    }
    let approval = if app.card_approval().is_some() {
        layout::APPROVAL_HEIGHT
    } else {
        0
    };
    (layout::HEADER_HEIGHT + approval + detail_height(app) + 1)
        .saturating_add(main_height(app, width, now))
}

/// How tall the main card is when all of the view shows.
fn main_height(app: &App, width: u16, now: i64) -> u16 {
    let inner = usize::from(width.saturating_sub(4));
    let main = match app.view {
        View::Tree => tree_lines(app, inner, now).0.len(),
        View::Graph => graph_of(app, now).height,
        View::Timeline => {
            let nodes = app.tree.nodes.iter();
            nodes.filter(|n| matches!(n.id, NodeId::Worker(_))).count() + 2
        }
        // A line per ask, and the selected one's text under it.
        View::Asks => app.asks.len() + usize::from(!app.asks.is_empty()),
        // The header line and a line per task.
        View::Board => app.tasks.len() + 1,
        // Cards of their own in place of the main card.
        View::Stats => {
            let rows: usize = stats_cards(app).iter().map(|(_, lines)| lines.len() + 2).sum();
            return u16::try_from(rows).unwrap_or(u16::MAX);
        }
    };
    u16::try_from(main.max(1) + 2).unwrap_or(u16::MAX)
}

fn detail_height(app: &App) -> u16 {
    let lines = match app.selected_worker() {
        Some(w) if app.detail_open => {
            let task = app.task_of(w);
            app.detail_events(&w.name, task.as_deref())
                .len()
                .clamp(1, DETAIL_LINES)
        }
        Some(_) => 1,
        None => return 0,
    };
    lines as u16 + 2
}

/// Draw a frame, and say how much of each request's command or path it showed.
pub fn draw(frame: &mut Frame, app: &App, now: i64) -> Seen {
    let area = frame.area();
    let mut seen = Seen::new();
    if app.reading.is_some() {
        request_view(frame.buffer_mut(), area, app, now, &mut seen);
        return seen;
    }
    if app.inside.is_some() {
        super::inside::draw(frame.buffer_mut(), area, app, now, &mut seen);
        return seen;
    }
    if app.focus.is_some() {
        focus::draw(frame.buffer_mut(), area, app, now, &mut seen);
        return seen;
    }
    let main = main_height(app, area.width, now);
    let buf = frame.buffer_mut();
    let heights = layout::heights(
        area.height,
        main,
        app.card_approval().is_some(),
        detail_height(app),
    );
    let mut y = area.y;
    let mut next = |height: u16| {
        let part = Rect { y, height, ..area };
        y += height;
        part
    };
    header(buf, next(heights.header), app);
    main_card(buf, next(heights.main), app, now);
    approval_card(buf, next(heights.approval), app, &mut seen);
    detail_card(buf, next(heights.detail), app);
    footer(buf, next(heights.footer), app, now);
    seen
}

/// The most of `text`'s command or path that `room` columns show.
pub(super) fn sight_in(text: &str, room: usize) -> Sight {
    // Both measures must fit, as they count some character sequences differently.
    if room == 0 {
        Sight::Hidden
    } else if fit(text, room).2 && columns(text) <= room {
        Sight::Whole
    } else {
        Sight::Cut
    }
}

/// The title of a request's card.
fn asking_title(worker: &str, wants: &str) -> Vec<(String, Style)> {
    let (glyph, glyph_style) = mark(worker);
    vec![
        ("⏸ ".to_owned(), amber()),
        (format!("{glyph} "), glyph_style),
        (one_line(worker), bold()),
        (wants.to_owned(), amber()),
    ]
}

/// The detail card grown to the whole screen: the request read whole.
fn request_view(buf: &mut Buffer, area: Rect, app: &App, now: i64, seen: &mut Seen) {
    let Some(asked) = app.card_approval() else {
        return;
    };
    let foot = 1.min(area.height);
    let above = Rect {
        height: area.height - foot,
        ..area
    };
    let below = Rect {
        y: area.y + above.height,
        height: foot,
        ..area
    };
    footer(buf, below, app, now);
    if above.height == 0 {
        return;
    }
    let title = asking_title(&asked.worker, " wants to run · the whole request");
    let held = app
        .held
        .get(&asked.request_id)
        .map(|why| (format!("held: {}", one_line(why)), amber()));
    let inside = card(buf, above, title, held, amber());
    let width = usize::from(inside.width);
    let cwd = app.worker(&asked.worker).map(|w| w.cwd.as_str());
    let (rows, sight) = request::detail(asked, cwd, width, inside.height.into());
    for (at, row) in rows.into_iter().enumerate() {
        let (text, style) = match row {
            Row::Subject(text) => (text, bold()),
            Row::Other(text) => (text, Style::new()),
            Row::More(n) => (format!("… {n} more lines"), amber()),
        };
        put(buf, inside, at as u16, &line(vec![(text, style)], width));
    }
    seen.insert(asked.request_id.clone(), sight);
}

pub(super) fn header(buf: &mut Buffer, area: Rect, app: &App) {
    if area.height == 0 {
        return;
    }
    let host = one_line(&app.host);
    let mut keys = None;
    let title = if let Some(supervisor) = &app.focus {
        let (glyph, glyph_style) = mark(supervisor);
        let (at, all) = app.focus_position();
        let right = "[ ] switch · esc all";
        keys = Some((right.to_owned(), dim()));
        let room = usize::from(area.width).saturating_sub(6);
        let budget = room.saturating_sub(columns(right) + 4);
        let name = one_line(supervisor);
        let pos = format!(" · {at} of {all}");
        let model = app.supervisor_model(supervisor).map(|m| cut(&m, MODEL_MAX));
        let full = if app.full(supervisor) { " · full" } else { "" };
        let fixed = columns("FleetOS ─ ")
            + columns(" ─ focus: ")
            + columns(glyph)
            + 1
            + columns(&name)
            + columns(full)
            + columns(&pos);
        let model_cols = model.as_ref().map_or(0, |m| 3 + columns(m));
        // A long hostname gives way first so the supervisor, its model and position stay whole.
        let host = if fixed + columns(&host) + model_cols <= budget {
            host
        } else {
            cut(&host, budget.saturating_sub(fixed + model_cols).max(6))
        };
        let model = model.map(|m| {
            let taken = fixed + columns(&host) + 3;
            cut(&m, budget.saturating_sub(taken).max(8))
        });
        let mut pieces = vec![
            (format!("FleetOS ─ {host}"), bold()),
            (" ─ focus: ".to_owned(), bold()),
            (format!("{glyph} "), glyph_style),
            (name, bold()),
        ];
        if let Some(model) = model {
            pieces.push((format!(" · {model}"), dim()));
        }
        if !full.is_empty() {
            pieces.push((full.to_owned(), amber()));
        }
        pieces.push((pos, bold()));
        pieces
    } else {
        vec![(format!("FleetOS ─ {host}"), bold())]
    };
    let inside = card(buf, area, title, keys, dim());
    let width = usize::from(inside.width);
    let (live, waiting, tokens) = app.totals();
    let status = match &app.link {
        Link::Online => None,
        Link::Connecting => Some(("connecting to fleetosd…".to_owned(), dim())),
        Link::Offline(why) => Some((
            format!("no daemon, retrying: {}", one_line(why)),
            Style::new().fg(Color::Red),
        )),
    };
    let tokens = layout::tokens(tokens);
    let waiting_style = if waiting > 0 { amber() } else { Style::new() };
    let totals = |long: bool| {
        let (live_word, waiting_word, tokens_word) = if long {
            (" workers live", " waiting on you", " tokens")
        } else {
            (" live", " waiting", " tok")
        };
        // Of everything, the live workers count against the machine's limit.
        let count = match (&app.focus, &app.limits) {
            (None, Some(limits)) => format!("{live} of {} workers", limits.max_workers),
            _ => format!("{live}{live_word}"),
        };
        let mut pieces = vec![
            (count, Style::new()),
            (" · ".to_owned(), dim()),
            (format!("{waiting}{waiting_word}"), waiting_style),
            (" · ".to_owned(), dim()),
            (format!("{tokens}{tokens_word}"), Style::new()),
        ];
        // Asks between agents that are no workers count too: they are work going on.
        if app.focus.is_none() && !app.asks.is_empty() {
            let word = if long { " asks open" } else { " asks" };
            pieces.push((" · ".to_owned(), dim()));
            pieces.push((format!("{}{word}", app.asks.len()), Style::new()));
        }
        if let Some((used, budget, daily)) = app.focus_budget() {
            let word = if long { "subtree budget" } else { "budget" };
            let (spent, budget_text) = (layout::tokens(used), layout::tokens(budget));
            // Over it, the daemon refuses the next spawn or dispatch.
            let color = match used > budget {
                true => Style::new().fg(Color::Red),
                false => Style::new(),
            };
            pieces.push((" · ".to_owned(), dim()));
            let today = if daily { " today" } else { "" };
            pieces.push((format!("{word} {spent} of {budget_text}{today}"), color));
        }
        pieces
    };
    let size = |pieces: &[(String, Style)]| pieces.iter().map(|(t, _)| columns(t)).sum::<usize>();
    // Counts from before the daemon went away would pass for current ones.
    if let Some((text, style)) = status {
        put(buf, inside, 0, &line(vec![(text, style)], width));
        return;
    }
    let mut shown = totals(true);
    if size(&shown) > width {
        shown = totals(false);
    }
    let pad = width.saturating_sub(size(&shown));
    shown.insert(0, (" ".repeat(pad), Style::new()));
    put(buf, inside, 0, &line(shown, width));
}

fn main_card(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    if area.height == 0 {
        return;
    }
    let title = match app.view {
        View::Tree => "tree · who supervises whom",
        View::Graph => "graph · ▼ supervises  ┊ handed over",
        View::Timeline => "timeline · last 30 minutes",
        View::Stats => return stats_view(buf, area, app),
        View::Asks => "asks · open threads between any agents",
        View::Board => "board · tasks, latest change first",
    };
    let inside = card(buf, area, vec![(title.into(), bold())], None, dim());
    // Asks between live agents are there with no worker at all.
    if app.view == View::Asks {
        return asks_view(buf, inside, app, now);
    }
    if app.view == View::Board {
        return board_view(buf, inside, app, now);
    }
    if app.tree.nodes.is_empty() && app.exited_count() > 0 {
        let text = format!(
            "all exited: e shows {} · fleetos prune forgets them",
            app.exited_count()
        );
        let text = line(vec![(text, dim())], inside.width.into());
        put(buf, inside, 0, &text);
        return;
    }
    if app.tree.nodes.is_empty() {
        let asks = format!(
            "no workers yet: fleetos spawn --kind <kind> · k shows {} open asks",
            app.asks.len()
        );
        let text = match app.link {
            Link::Online if !app.asks.is_empty() => asks.as_str(),
            Link::Online => "no workers yet: fleetos spawn --kind <kind>",
            _ => "waiting for fleetosd (an agent session or `fleetos daemon` starts it)",
        };
        let text = line(vec![(text.into(), dim())], inside.width.into());
        put(buf, inside, 0, &text);
        return;
    }
    match app.view {
        View::Tree => tree_view(buf, inside, app, now),
        View::Graph => graph_view(buf, inside, app, now),
        View::Timeline => timeline_view(buf, inside, app, now),
        View::Stats | View::Asks | View::Board => {}
    }
}

/// What an ask's answerer is doing, as the asks view says it: its woken turn's last event and
/// tool call, else the answerer's latest progress line.
pub(super) fn ask_activity(ask: &AskRow) -> (String, Style) {
    if let Some(a) = &ask.answering {
        let ms = |s: u64| i64::try_from(s.saturating_mul(1000)).unwrap_or(i64::MAX);
        let when = match a.quiet_s {
            Some(q) => format!("quiet {}", layout::age(ms(q))),
            None => format!("running {}", layout::rough_age(ms(a.for_s))),
        };
        let doing = a.doing.as_deref().map(|d| format!(" · {}", one_line(d)));
        return (format!("{when}{}", doing.unwrap_or_default()), Style::new());
    }
    match &ask.progress {
        Some(p) => (format!("progress: {}", one_line(p)), Style::new()),
        None => (String::new(), dim()),
    }
}

/// An ask's state word and its style: waiting to be read is amber, as the answer is not
/// being worked on yet.
fn ask_state(state: &str) -> (String, Style) {
    let style = match state {
        "queued" | "delivered" => amber(),
        _ => Style::new(),
    };
    (state.to_owned(), style)
}

/// The asks view: one line per open ask, newest first, the selected one with its text.
fn asks_view(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    let width = usize::from(area.width);
    if app.asks.is_empty() {
        let text = match app.link {
            Link::Online => "no open asks",
            _ => "waiting for fleetosd (an agent session or `fleetos daemon` starts it)",
        };
        put(buf, area, 0, &line(vec![(text.into(), dim())], width));
        return;
    }
    let pair = |a: &AskRow| format!("{} → {}", one_line(&a.from), one_line(&a.to));
    let pair_width = app.asks.iter().map(|a| columns(&pair(a))).max().unwrap_or(0);
    let pair_width = pair_width.min(width / 2);
    let selected = app.ask_index();
    let mut rows: Vec<Line<'static>> = Vec::new();
    for (at, ask) in app.asks.iter().enumerate() {
        let here = selected == Some(at);
        let age = layout::rough_age(now - ask.created_at.saturating_mul(1000));
        let (mark_text, mark_style) = mark(&ask.to);
        let (state, state_style) = ask_state(&ask.state);
        let (doing, doing_style) = ask_activity(ask);
        let left = format!("{}{mark_text} ", if here { "› " } else { "  " });
        let fixed = columns(&left) + pair_width + 2 + 10 + 2 + columns(&age) + 1;
        let room = width.saturating_sub(fixed);
        let (doing, _, _) = fit(&doing, room);
        let pad = room.saturating_sub(columns(&doing));
        let name_style = if here { bold() } else { Style::new() };
        let (pair_text, _, _) = fit(&pair(ask), pair_width);
        let pair_pad = pair_width.saturating_sub(columns(&pair_text));
        rows.push(line(
            vec![
                (left, mark_style),
                (format!("{pair_text}{}  ", " ".repeat(pair_pad)), name_style),
                (format!("{state:<10}  "), state_style),
                (format!("{doing}{} ", " ".repeat(pad)), doing_style),
                (age, dim()),
            ],
            width,
        ));
        if here {
            let text = format!("    \"{}\"", one_line(&ask.text));
            rows.push(line(vec![(text, dim())], width));
        }
    }
    // Keep the selection on the screen.
    let height = usize::from(area.height);
    let at = selected.unwrap_or(0) + 1;
    let skip = (at + 1).saturating_sub(height);
    for (row, text) in rows.iter().skip(skip).enumerate() {
        put(buf, area, row as u16, text);
    }
}

/// The last path segment of a git remote, without `.git`: `git@h:org/repo.git` is `repo`.
fn short_repo(remote: &str) -> String {
    let trimmed = remote.trim().trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    last.strip_suffix(".git").unwrap_or(last).to_owned()
}

/// A pull request as the board shows it: `#12` for a `.../pull/12` link, else as given.
fn short_pr(pr: &str) -> String {
    let pr = pr.trim().trim_end_matches('/');
    match pr.rsplit_once("/pull/") {
        Some((_, number)) => format!("#{number}"),
        None => pr.to_owned(),
    }
}

/// The board view: a table with a line per task, unfinished ones first and the latest change
/// first in each part. An unfinished task whose pull request another worker also implements
/// is amber and marked.
fn board_view(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    let width = usize::from(area.width);
    if app.tasks.is_empty() {
        let text = match app.link {
            Link::Online => "no tasks yet",
            _ => "waiting for fleetosd (an agent session or `fleetos daemon` starts it)",
        };
        put(buf, area, 0, &line(vec![(text.into(), dim())], width));
        return;
    }
    const HEAD: [&str; 8] = [
        "task",
        "worker",
        "repo",
        "branch",
        "PR",
        "role",
        "state",
        "last change",
    ];
    let tasks = app.board();
    let cells: Vec<[String; 8]> = tasks
        .iter()
        .map(|t| {
            let or_dash = |v: Option<String>| v.map_or_else(|| "-".to_owned(), |v| one_line(&v));
            [
                t.id.chars().take(8).collect(),
                one_line(&t.worker),
                or_dash(t.repo.as_deref().map(short_repo).filter(|r| !r.is_empty())),
                or_dash(t.branch.clone()),
                or_dash(t.pr.as_deref().map(short_pr).filter(|p| !p.is_empty())),
                or_dash(t.role.clone()),
                t.state.clone(),
                t.changed_ms()
                    .map_or_else(|| "-".to_owned(), |ms| layout::rough_age(now - ms)),
            ]
        })
        .collect();
    // Each column is as wide as its widest cell, up to a cap; too wide a table takes columns
    // from the widest first, down to a floor, and the last cut is the line's.
    let caps = [8, 28, 20, 28, 12, 11, 15, 11];
    let mut widths: Vec<usize> = (0..8)
        .map(|c| {
            let longest = cells.iter().map(|r| columns(&r[c])).max().unwrap_or(0);
            longest.max(columns(HEAD[c])).min(caps[c])
        })
        .collect();
    // Two columns for the mark, two between columns.
    let spare = |w: &[usize]| 2 + w.iter().sum::<usize>() + 2 * (w.len() - 1);
    while spare(&widths) > width {
        let (widest, longest) = widths
            .iter()
            .enumerate()
            .max_by_key(|(_, w)| **w)
            .map(|(i, w)| (i, *w))
            .unwrap_or((0, 0));
        if longest <= 4 {
            break;
        }
        widths[widest] -= 1;
    }
    let row = |texts: Vec<&str>, mark: &str, style: Style| {
        let mut pieces = vec![(mark.to_owned(), style)];
        for (c, text) in texts.into_iter().enumerate() {
            let (cut, _, _) = fit(text, widths[c]);
            let pad = widths[c].saturating_sub(columns(&cut));
            let gap = if c + 1 < widths.len() { "  " } else { "" };
            pieces.push((format!("{cut}{}{gap}", " ".repeat(pad)), style));
        }
        line(pieces, width)
    };
    put(buf, area, 0, &row(HEAD.to_vec(), "  ", dim()));
    for (at, (task, cell)) in tasks.iter().zip(&cells).enumerate() {
        let clash = app.pr_clash(task);
        let style = if clash {
            amber()
        } else if task.finished() {
            dim()
        } else {
            match task.state.as_str() {
                "running" => Style::new().fg(Color::Green),
                "awaiting_approval" => amber(),
                _ => Style::new(),
            }
        };
        let texts = cell.iter().map(String::as_str).collect();
        put(
            buf,
            area,
            at as u16 + 1,
            &row(texts, if clash { "⚠ " } else { "  " }, style),
        );
    }
}

/// The cards of the stats view, each a title and its lines: the parts of the `stats` report
/// of the last hour, or one card that says why there is none.
fn stats_cards(app: &App) -> Vec<(String, Vec<String>)> {
    let Some(report) = &app.stats else {
        let why = match app.link {
            Link::Online => "no stats from fleetosd (one from before `fleetos stats` has none)",
            _ => "waiting for fleetosd (an agent session or `fleetos daemon` starts it)",
        };
        return vec![("stats".into(), vec![why.into()])];
    };
    crate::stats::sections(report)
        .into_iter()
        .map(|section| (section.title.to_owned(), section.lines))
        .collect()
}

/// The stats view: a card for each part of the report, one under the other, as many as fit.
fn stats_view(buf: &mut Buffer, area: Rect, app: &App) {
    let window = format!("last {}", super::poll::STATS_SINCE);
    let mut y = area.y;
    for (at, (title, lines)) in stats_cards(app).into_iter().enumerate() {
        let left = area.bottom().saturating_sub(y);
        // A card of no line says nothing.
        if left < 3 {
            break;
        }
        let height = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX).min(left);
        let part = Rect { y, height, ..area };
        y += height;
        // The first card says what time all of them are of.
        let right = (at == 0).then(|| (window.clone(), dim()));
        let inside = card(buf, part, vec![(title, bold())], right, dim());
        for (row, text) in lines.into_iter().enumerate() {
            let text = line(vec![(text, Style::new())], inside.width.into());
            put(buf, inside, row as u16, &text);
        }
    }
}

/// A worker's state as every view words it.
#[derive(Default)]
pub(super) struct StateText {
    /// The state and how long the worker has been in it.
    pub text: String,
    pub style: Style,
    /// ` · task 56m`, how long the whole task has run, where that is not the same time. A view
    /// shows it dimmed, and only where it has room.
    pub total: Option<String>,
}

pub(super) fn state_text(app: &App, name: &str, now: i64) -> StateText {
    let Some(w) = app.worker(name) else {
        return StateText::default();
    };
    let shown = app.shown(w);
    let in_state = app.state_age(w, now);
    let age = in_state.map_or_else(String::new, |ms| format!(" {}", layout::age(ms)));
    let total = app
        .task_age(w, now)
        .filter(|ms| Some(*ms) != in_state)
        .map(|ms| format!(" · task {}", layout::rough_age(ms)));
    StateText {
        text: format!("{} {}{age}", shown.glyph(), shown.word()),
        style: state_style(shown),
        total,
    }
}

/// The tree view's lines, and which of them belong to the selection: its first and how many.
fn tree_lines(app: &App, width: usize, now: i64) -> (Vec<Line<'static>>, (usize, usize)) {
    let rows = layout::tree_rows(&app.tree, &app.collapsed);
    // The marker, the branch, the fold sign and the mark come before the name.
    let lead = |branch: &str| 2 + columns(branch) + 4;
    let widest = rows
        .iter()
        .map(|r| lead(&r.branch) + columns(app.tree.nodes[r.node].id.name()))
        .max()
        .unwrap_or(0);
    let worker_model_widest = app
        .workers
        .iter()
        .map(|w| columns(&model_name(w.model.as_deref())))
        .max()
        .unwrap_or(0);
    let supervisor_model_widest = rows
        .iter()
        .filter_map(|r| match &app.tree.nodes[r.node].id {
            NodeId::Supervisor(name) => app.supervisor_model(name),
            NodeId::Worker(_) => None,
        })
        .map(|m| columns(&m))
        .max()
        .unwrap_or(0);
    let model_widest = worker_model_widest
        .max(supervisor_model_widest)
        .min(MODEL_MAX);
    // Models give way first, down to MODEL_MIN, then names, so the state and the tokens stay
    // on an 80 column screen.
    let room = width.saturating_sub(STATE_WIDTH + TOKENS_WIDTH + 3);
    let spare = room.saturating_sub(widest + 2).max(MODEL_MIN);
    let model_width = model_widest.min(spare);
    let name_width = widest.min(room.saturating_sub(model_width + 2).max(24));
    // The state column grows for the tasks' totals only where that takes nothing from the
    // rest of a row.
    let with_totals = app
        .workers
        .iter()
        .map(|w| {
            let state = state_text(app, &w.name, now);
            columns(&state.text) + state.total.map_or(0, |t| columns(&t))
        })
        .fold(STATE_WIDTH, usize::max);
    let totals = name_width + model_width + 4 + with_totals + TOKENS_WIDTH <= width;
    let state_width = if totals { with_totals } else { STATE_WIDTH };
    let mut lines = Vec::new();
    let mut selected = (0, 1);
    for row in rows {
        let node = &app.tree.nodes[row.node];
        let name = node.id.name();
        let is_selected = app.selected.as_ref() == Some(&node.id);
        let folded = app.collapsed.contains(&node.id);
        let sign = match (node.children.is_empty(), folded) {
            (true, _) => " ",
            (false, true) => "▸",
            (false, false) => "▾",
        };
        let (glyph, glyph_style) = mark(name);
        let room = name_width.saturating_sub(lead(&row.branch));
        let shown_name = cut(&one_line(name), room);
        let pad = room.saturating_sub(columns(&shown_name));
        let worker = match &node.id {
            NodeId::Worker(_) => app.worker(name),
            NodeId::Supervisor(_) => None,
        };
        let exited = worker.is_some_and(|w| w.state == "exited");
        let name_style = match (is_selected, exited) {
            (true, _) => bold().add_modifier(Modifier::UNDERLINED),
            (false, true) => dim(),
            (false, false) => Style::new(),
        };
        let state = match worker {
            Some(_) => state_text(app, name, now),
            None => {
                let (text, style) = match app.full(name) {
                    true => ("supervisor · full", amber()),
                    false => ("supervisor", dim()),
                };
                StateText {
                    text: text.to_owned(),
                    style,
                    total: None,
                }
            }
        };
        let total = state.total.filter(|_| totals).unwrap_or_default();
        let state_pad = state_width.saturating_sub(columns(&state.text) + columns(&total));
        let (model, model_dim) = match worker {
            Some(w) => (model_name(w.model.as_deref()), exited),
            None => match app.supervisor_model(name) {
                Some(m) => {
                    let unknown = m == "unknown";
                    (m, unknown)
                }
                None => (String::new(), false),
            },
        };
        let model = cut(&model, model_width);
        let model_pad = " ".repeat(model_width.saturating_sub(columns(&model)) + 2);
        let spent = match worker {
            Some(w) if folded => layout::tokens(app.rollup(row.node).tokens.max(w.tokens())),
            Some(w) if w.usage.is_some() => layout::tokens(w.tokens()),
            _ => String::new(),
        };
        let mut pieces = vec![
            (if is_selected { "› " } else { "  " }.to_owned(), bold()),
            (row.branch.clone(), dim()),
            (format!("{sign} "), Style::new()),
            (format!("{glyph} "), glyph_style),
            (shown_name, name_style),
            (" ".repeat(pad + 2), Style::new()),
            (model, if model_dim { dim() } else { Style::new() }),
            (model_pad, Style::new()),
            (state.text, state.style),
            (total, dim()),
            (" ".repeat(state_pad), Style::new()),
            (format!("{spent:>TOKENS_WIDTH$}"), Style::new()),
        ];
        let tags = worker
            .and_then(|w| app.limit_tags(w))
            .map(|tags| (tags, Style::new()));
        let handed = worker
            .and_then(|w| app.handed_from(w))
            .map(|from| (format!("⇠ handed over from {}", one_line(from)), dim()));
        let mut used: usize = pieces.iter().map(|(t, _)| columns(t)).sum();
        let mut under = Vec::new();
        let indent = format!("  {}{}", row.below, "    ");
        // Beside the row where they fit, else on lines of their own.
        for (text, style) in tags.into_iter().chain(handed) {
            if used + 2 + columns(&text) <= width {
                used += 2 + columns(&text);
                pieces.push((format!("  {text}"), style));
            } else {
                under.push(line(vec![(indent.clone(), dim()), (text, style)], width));
            }
        }
        if folded {
            let sum = app.rollup(row.node);
            let (glyph, style) = if sum.waiting > 0 {
                ("⏸ ", amber())
            } else {
                ("", dim())
            };
            under.push(line(
                vec![
                    (indent, dim()),
                    (format!("{glyph}{}", sum.summary()), style),
                ],
                width,
            ));
        }
        if is_selected {
            selected = (lines.len(), 1 + under.len());
        }
        lines.push(line(pieces, width));
        lines.append(&mut under);
    }
    (lines, selected)
}

fn tree_view(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    let (lines, (first, count)) = tree_lines(app, area.width.into(), now);
    let from = layout::pan(first, count, lines.len(), area.height.into());
    for (row, text) in lines.iter().skip(from).take(area.height.into()).enumerate() {
        put(buf, area, row as u16, text);
    }
}

/// The three lines inside a graph card: the state, the model under it, and the usage or what a
/// folded branch adds up to. Beside them, what goes dimmed after the state: the task's total,
/// where the widest card has room for it.
fn card_lines(app: &App, node: usize, now: i64) -> ([(String, Style); 3], String) {
    let id = &app.tree.nodes[node].id;
    let folded = app.collapsed.contains(id);
    let sum = app.rollup(node);
    let summary = (
        sum.summary(),
        if sum.waiting > 0 && folded {
            amber()
        } else {
            dim()
        },
    );
    let NodeId::Worker(name) = id else {
        let role = match app.full(id.name()) {
            true => ("supervisor · full".into(), amber()),
            false => ("supervisor".into(), dim()),
        };
        let lines = match app.supervisor_model(id.name()) {
            Some(model) => [role, (model, dim()), summary],
            None => [role, summary, (String::new(), dim())],
        };
        return (lines, String::new());
    };
    let state = state_text(app, name, now);
    let room = (CARD_MAX - 4).saturating_sub(columns(&state.text));
    let total = state.total.filter(|t| columns(t) <= room);
    let total = total.unwrap_or_default();
    let state = (state.text, state.style);
    let worker = app.worker(name);
    let model = model_name(worker.and_then(|w| w.model.as_deref()));
    let model = match worker.and_then(|w| app.limit_tags(w)) {
        // On the model's line, and the model gives way, so a widest card shows them whole.
        Some(tags) => {
            let room = (CARD_MAX - 4).saturating_sub(columns(&tags) + 3);
            format!("{} · {tags}", cut(&model, room))
        }
        None => model,
    };
    let model = (model, dim());
    if folded {
        return ([state, model, summary], total);
    }
    let usage = (usage_text(app, name), Style::new());
    ([state, model, usage], total)
}

/// A worker's latest turns as a sparkline, its total tokens, and its context where known.
pub(super) fn usage_text(app: &App, name: &str) -> String {
    let worker = app.worker(name);
    let mut spent = worker
        .filter(|w| w.usage.is_some())
        .map_or_else(|| "no usage yet".into(), |w| layout::tokens(w.tokens()));
    // What each further turn reads again: the cost of giving this worker more work.
    if let Some(ctx) = worker.and_then(|w| w.context_tokens) {
        spent = format!("{spent} · ctx {}", layout::tokens(ctx));
    }
    let turns = app.history.get(name).map(|h| h.turns.iter().copied());
    let spark = turns.map(layout::sparkline).unwrap_or_default();
    if spark.is_empty() {
        spent
    } else {
        format!("{spark}  {spent}")
    }
}

fn graph_of(app: &App, now: i64) -> layout::Graph {
    let handed: Vec<Handed> = (0..app.tree.nodes.len())
        .filter_map(|to| {
            let NodeId::Worker(name) = &app.tree.nodes[to].id else {
                return None;
            };
            let from = app.handed_from(app.worker(name)?)?;
            Some(Handed {
                to,
                from: app.tree.find(&NodeId::Worker(from.to_owned())),
                from_name: one_line(from),
            })
        })
        .collect();
    let width = |node: usize| {
        // `╭─ ✻ name ─╮` takes the name and seven more.
        let title = columns(app.tree.nodes[node].id.name()) + 9;
        let (lines, total) = card_lines(app, node, now);
        let state = columns(&lines[0].0) + columns(&total) + 4;
        lines
            .iter()
            .map(|(text, _)| columns(text) + 4)
            .fold(title.max(state), usize::max)
            .clamp(CARD_MIN, CARD_MAX)
    };
    layout::graph(&app.tree, &app.collapsed, width, &handed)
}

/// What one graph card shows: its title, border and three lines, and what goes dimmed after
/// the first line where there is room.
pub(super) struct Face {
    pub title: String,
    pub border: Style,
    pub lines: [(String, Style); 3],
    pub total: String,
}

fn graph_view(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    let graph = graph_of(app, now);
    let face = |node: usize| {
        let node_id = &app.tree.nodes[node].id;
        let name = node_id.name();
        let is_selected = app.selected.as_ref() == Some(node_id);
        let waits = matches!(node_id, NodeId::Worker(_)) && app.waits(name)
            || app.collapsed.contains(node_id) && app.rollup(node).waiting > 0;
        let fold = match app.collapsed.contains(node_id) {
            true => "▸ ",
            false => "",
        };
        let (lines, total) = card_lines(app, node, now);
        Face {
            title: format!("{fold}{}", one_line(name)),
            border: border_style(waits, is_selected),
            lines,
            total,
        }
    };
    paint_graph(buf, area, &app.tree, &graph, app.selected.as_ref(), &face);
}

/// A card's border: amber while it waits on you, bold when selected.
pub(super) fn border_style(waits: bool, selected: bool) -> Style {
    match (waits, selected) {
        (true, true) => amber().add_modifier(Modifier::BOLD),
        (true, false) => amber(),
        (false, true) => Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        (false, false) => dim(),
    }
}

/// Paint a laid-out graph of `tree`'s cards, scrolled so the selected card shows.
pub(super) fn paint_graph(
    buf: &mut Buffer,
    area: Rect,
    tree: &super::state::Tree,
    graph: &layout::Graph,
    selected: Option<&NodeId>,
    face: &dyn Fn(usize) -> Face,
) {
    let (width, height) = (usize::from(area.width), usize::from(area.height));
    let chosen = selected.and_then(|id| tree.find(id)).and_then(|n| graph.place(n));
    let (from_x, from_y) = chosen.map_or((0, 0), |p| {
        (
            layout::pan(p.x, p.width, graph.width, width),
            layout::pan(p.y, CARD_HEIGHT, graph.height, height),
        )
    });
    // A graph narrower than the card sits in its middle.
    let pad = width.saturating_sub(graph.width) / 2;
    // Text at a place in the graph, as much of it as the window shows.
    let mut paint = |x: usize, y: usize, text: &str, style: Style| {
        let Some(row) = y.checked_sub(from_y).filter(|r| *r < height) else {
            return;
        };
        let mut x = x + pad;
        for c in text.chars() {
            let size = columns(c.encode_utf8(&mut [0; 4]));
            if let Some(col) = x.checked_sub(from_x).filter(|c| c + size <= width) {
                let at = (area.x + col as u16, area.y + row as u16);
                buf.set_stringn(at.0, at.1, c.encode_utf8(&mut [0; 4]), size, style);
            }
            x += size;
        }
    };
    for &(x, y, c) in &graph.dotted {
        paint(x, y, c.encode_utf8(&mut [0; 4]), amber());
    }
    for &(x, y, c) in &graph.solid {
        paint(x, y, c.encode_utf8(&mut [0; 4]), dim());
    }
    for (x, y, text, room) in &graph.labels {
        paint(*x, *y, &cut(text, *room), amber());
    }
    for p in &graph.places {
        let node = &tree.nodes[p.node];
        let name = node.id.name();
        let Face {
            title,
            border,
            lines,
            total,
        } = face(p.node);
        let (glyph, glyph_style) = mark(name);
        let lead = if selected == Some(&node.id) { "›" } else { "─" };
        let title = cut(&title, p.width.saturating_sub(7));
        let fill = p.width.saturating_sub(columns(&title) + 7);
        paint(p.x, p.y, &format!("╭{lead} "), border);
        paint(p.x + 3, p.y, glyph, glyph_style);
        paint(p.x + 5, p.y, &title, bold());
        paint(
            p.x + 5 + columns(&title),
            p.y,
            &format!(" {}╮", "─".repeat(fill)),
            border,
        );
        let after = columns(&lines[0].0);
        for (i, (text, style)) in lines.into_iter().enumerate() {
            let y = p.y + 1 + i;
            paint(p.x, y, &format!("│{}│", " ".repeat(p.width - 2)), border);
            paint(p.x + 2, y, &cut(&text, p.width - 4), style);
        }
        if after + columns(&total) <= p.width - 4 {
            paint(p.x + 2 + after, p.y + 1, &total, dim());
        }
        let bottom = format!("╰{}╯", "─".repeat(p.width - 2));
        paint(p.x, p.y + CARD_HEIGHT - 1, &bottom, border);
    }
}

fn timeline_view(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    let width = usize::from(area.width);
    let workers: Vec<&str> = app
        .tree
        .all()
        .into_iter()
        .filter_map(|n| match &app.tree.nodes[n].id {
            NodeId::Worker(name) => Some(name.as_str()),
            NodeId::Supervisor(_) => None,
        })
        .collect();
    let widest = workers.iter().map(|w| columns(w)).max().unwrap_or(0);
    let name_width = widest.min((width / 3).max(12));
    let tags = |name: &str| app.worker(name).and_then(|w| app.limit_tags(w));
    let tags_widest = workers
        .iter()
        .filter_map(|name| tags(name))
        .map(|t| columns(&t))
        .max()
        .unwrap_or(0);
    // A column for the limit tags, unless it would leave the time no room.
    let tags_width = match tags_widest {
        0 => 0,
        widest if width >= name_width + 6 + widest + 2 + 24 => widest + 2,
        _ => 0,
    };
    let start = name_width + 6 + tags_width;
    let cells = width.saturating_sub(start);
    let selected = workers
        .iter()
        .position(|w| app.selected.as_ref().is_some_and(|s| s.name() == *w))
        .unwrap_or(0);
    // The last two rows hold the time axis and the legend.
    let rows = usize::from(area.height.saturating_sub(2)).max(1);
    let from = layout::pan(selected, 1, workers.len(), rows);
    let mut row = 0;
    for (i, name) in workers.iter().enumerate().skip(from).take(rows) {
        let (glyph, glyph_style) = mark(name);
        let shown_name = cut(&one_line(name), name_width);
        let pad = name_width.saturating_sub(columns(&shown_name));
        let name_style = if i == selected {
            bold().add_modifier(Modifier::UNDERLINED)
        } else {
            Style::new()
        };
        let mut pieces = vec![
            (if i == selected { "› " } else { "  " }.to_owned(), bold()),
            (format!("{glyph} "), glyph_style),
            (shown_name, name_style),
            (" ".repeat(pad + 2), Style::new()),
        ];
        if tags_width > 0 {
            let tags = tags(name).unwrap_or_default();
            let pad = tags_width.saturating_sub(columns(&tags));
            pieces.push((tags, Style::new()));
            pieces.push((" ".repeat(pad), Style::new()));
        }
        let segments = app.history.get(*name).map(|h| h.segments.as_slice());
        let phases = layout::timeline(segments.unwrap_or_default(), now - WINDOW_MS, now, cells);
        pieces.extend(phases.chunk_by(|a, b| a == b).map(|run| {
            let (glyph, style) = phase_cell(run[0]);
            (glyph.repeat(run.len()), style)
        }));
        put(buf, area, row, &line(pieces, width));
        row += 1;
    }
    if cells >= 16 {
        let mut axis = format!("{}-30m", " ".repeat(start));
        let middle = start + cells / 2 - 2;
        axis.push_str(&" ".repeat(middle.saturating_sub(columns(&axis))));
        axis.push_str("-15m");
        axis.push_str(&" ".repeat((start + cells - 3).saturating_sub(columns(&axis))));
        axis.push_str("now");
        put(buf, area, row, &line(vec![(axis, dim())], width));
        row += 1;
    }
    let long = width >= 62;
    let mut legend = Vec::new();
    for (phase, words, short) in [
        (Phase::Busy, "busy or checking", "busy"),
        (Phase::Waiting, "waiting on approval", "waiting"),
        (Phase::Idle, "idle", "idle"),
    ] {
        let (glyph, style) = phase_cell(phase);
        legend.push((format!("  {glyph} "), style));
        legend.push((if long { words } else { short }.to_owned(), dim()));
    }
    put(buf, area, row, &line(legend, width));
}

fn phase_cell(phase: Phase) -> (&'static str, Style) {
    match phase {
        Phase::Busy => ("█", Style::new().fg(Color::Green)),
        Phase::Waiting => ("▒", amber()),
        Phase::Idle => ("░", dim()),
        Phase::Gone => (" ", Style::new()),
    }
}

fn approval_card(buf: &mut Buffer, area: Rect, app: &App, seen: &mut Seen) {
    let Some(request) = app.card_approval() else {
        return;
    };
    if area.height == 0 {
        return;
    }
    let title = asking_title(&request.worker, " wants to run");
    let held = app
        .held
        .get(&request.request_id)
        .map(|why| (format!("held: {}", one_line(why)), amber()));
    let inside = card(buf, area, title, held, amber());
    let width = usize::from(inside.width);
    let cwd = app.worker(&request.worker).map(|w| w.cwd.as_str());
    let command = request::one_row(request, cwd);
    let keys = if width >= 56 {
        "a allow · d deny · n note"
    } else {
        "a/d/n"
    };
    let room = width.saturating_sub(columns(keys) + 2);
    if inside.height > 0 {
        seen.insert(request.request_id.clone(), sight_in(&command, room));
    }
    let command = cut(&command, room);
    let pad = width.saturating_sub(columns(&command) + columns(keys));
    let text = line(
        vec![
            (command, bold()),
            (" ".repeat(pad), Style::new()),
            (keys.to_owned(), amber()),
        ],
        width,
    );
    put(buf, inside, 0, &text);
}

/// An event's data with the worker's `cwd`, for paths shown relative to it.
pub(super) fn with_cwd(event: &FeedEvent, cwd: Option<&str>) -> serde_json::Value {
    let mut data = event.data.clone();
    if let Some(fields) = data.as_object_mut()
        && !fields.contains_key("cwd")
    {
        fields.insert("cwd".into(), json!(cwd));
    }
    data
}

/// An event as the detail card shows it: a badge, its color and the detail.
pub(super) fn event_words(event: &FeedEvent, cwd: Option<&str>) -> (String, events::Color, String) {
    use events::Color::{Amber, Dim, Plain};
    let data = with_cwd(event, cwd);
    let field = |key: &str| data[key].as_str().unwrap_or("").to_owned();
    let first = |text: String| text.trim().lines().next().unwrap_or("").to_owned();
    let (badge, color, detail) = match event.kind.as_str() {
        "dispatched" => ("dispatched", Dim, format!("by {}", field("by"))),
        "started" => ("started", Dim, String::new()),
        "ready" => ("ready", Dim, String::new()),
        "checking" => ("checking", Plain, field("command")),
        "steered" => (
            "steer",
            Amber,
            format!("{} (by {})", first(field("text")), field("by")),
        ),
        "note" => ("note", Dim, first(field("text"))),
        "kill_requested" => ("kill", Amber, format!("by {}", field("by"))),
        kind => {
            let (badge, color, detail) = events::describe(kind, &data);
            let badge = if badge == "event" { kind } else { badge };
            return (badge.to_owned(), color, detail);
        }
    };
    (badge.to_owned(), color, detail)
}

pub(super) fn clock(app: &App, at: &str) -> String {
    let time = millis(at)
        .and_then(|ms| OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok())
        .map(|t| t.to_offset(app.zone));
    match time {
        Some(t) => format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second()),
        None => "--:--:--".into(),
    }
}

fn detail_card(buf: &mut Buffer, area: Rect, app: &App) {
    let Some(worker) = app.selected_worker() else {
        return;
    };
    if area.height == 0 {
        return;
    }
    let task = app.task_of(worker);
    let events = app.detail_events(&worker.name, task.as_deref());
    let model = format!(" · {}", model_name(worker.model.as_deref()));
    let title = match &task {
        Some(id) => {
            let prompt = app
                .tasks
                .iter()
                .find(|t| t.id == *id)
                .and_then(|t| t.prompt.trim().lines().next())
                .unwrap_or("");
            vec![
                (format!("task {id}"), bold()),
                (model, dim()),
                (format!(" · {}", one_line(prompt)), Style::new()),
            ]
        }
        None => vec![
            (one_line(&worker.name), bold()),
            (model, dim()),
            (" · no task yet".to_owned(), dim()),
        ],
    };
    let inside = card(buf, area, title, None, dim());
    let width = usize::from(inside.width);
    let rows = |event: &FeedEvent| {
        let (badge, color, detail) = event_words(event, Some(&worker.cwd));
        vec![
            (clock(app, &event.at), dim()),
            (format!("  {badge:<12}"), style(color)),
            (format!("  {}", one_line(&detail)), Style::new()),
        ]
    };
    if !app.detail_open {
        let mut summary = vec![(format!("▸ {} events · enter opens", events.len()), dim())];
        if let Some(last) = events.last() {
            summary.push((" · last ".to_owned(), dim()));
            let (badge, color, detail) = event_words(last, Some(&worker.cwd));
            summary.push((badge, style(color)));
            summary.push((format!(" {}", one_line(&detail)), Style::new()));
        }
        put(buf, inside, 0, &line(summary, width));
        return;
    }
    if events.is_empty() {
        let text = line(vec![("nothing has happened yet".into(), dim())], width);
        put(buf, inside, 0, &text);
    }
    let skip = events.len().saturating_sub(inside.height.into());
    for (row, event) in events.iter().skip(skip).enumerate() {
        put(buf, inside, row as u16, &line(rows(event), width));
    }
}

/// The last line: a prompt while one is open, what an action came to, or the keys.
pub(super) fn footer(buf: &mut Buffer, area: Rect, app: &App, now: i64) {
    if area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    // A prompt shows the end of what is typed, which is where the typing happens.
    let prompt = |ask: String, text: &str| {
        let room = width.saturating_sub(columns(&ask) + 2);
        let mut typed = one_line(text);
        // `one_line` trims, and a space just typed must still move the cursor.
        typed.push_str(&" ".repeat(text.len() - text.trim_end_matches(' ').len()));
        while columns(&typed) > room && !typed.is_empty() {
            typed.remove(0);
        }
        vec![
            (ask, amber()),
            (format!(" {typed}"), Style::new()),
            ("▏".to_owned(), bold()),
        ]
    };
    let pieces = match &app.mode {
        Mode::Note { worker, text, .. } => {
            prompt(format!("deny {worker}, note (enter sends, esc):"), text)
        }
        Mode::Handover { worker, text, .. } => prompt(
            format!("hand {worker} over to a kind or worker (enter, esc):"),
            text,
        ),
        Mode::Steer { worker, text, .. } => {
            prompt(format!("tell {worker} (enter sends, esc):"), text)
        }
        Mode::ConfirmCancel { worker, task } => {
            let mut ask = format!("cancel task {task} on {worker}? y/n");
            // The question and its keys matter more than the id.
            if columns(&ask) > width {
                ask = format!("cancel the task on {worker}? y/n");
            }
            vec![(ask, amber())]
        }
        Mode::Normal => match app.notice(now) {
            Some((text, failed)) => {
                let text = match app.notice_short() {
                    Some(short) if columns(text) > width => short,
                    _ => text,
                };
                let color = if failed { Color::Red } else { Color::Green };
                vec![(one_line(text), Style::new().fg(color))]
            }
            None if app.reading.is_some() => {
                let long = "a allow · d deny · n note   enter or esc back · q quit";
                let hints = if columns(long) <= width {
                    long
                } else {
                    "a/d/n · esc back · q"
                };
                vec![(hints.to_owned(), dim())]
            }
            None if app.inside.is_some() => {
                let hints = [
                    "esc back · ↑↓ scroll · s steer · c cancel · a allow · d deny · n note · h handover · q",
                    "esc back · ↑↓ · s steer · c cancel · a/d/n · h · q",
                    "esc · ↑↓ · s · c · a/d/n · q",
                ];
                let fits = hints.into_iter().find(|h| columns(h) <= width);
                vec![(fits.unwrap_or("esc back").to_owned(), dim())]
            }
            None => {
                let exited = exited_hint(app);
                let room = width.saturating_sub(columns(&exited));
                let hints = keys(room, app.focus.is_some());
                vec![(exited, amber()), (hints.to_owned(), dim())]
            }
        },
    };
    put(buf, area, 0, &line(pieces, width));
}

/// What the footer says of exited workers, ahead of the keys: how many are hidden, and the
/// key that shows or hides them. Nothing when there are none, or the view has no workers.
fn exited_hint(app: &App) -> String {
    let lists = app.focus.is_some() || !matches!(app.view, View::Stats | View::Asks);
    match app.exited_count() {
        0 => String::new(),
        _ if !lists => String::new(),
        _ if app.show_exited => "e hides exited · ".to_owned(),
        n => format!("{n} exited hidden, e shows · "),
    }
}

/// The key hints, shorter on a narrow screen.
fn keys(width: usize, focused: bool) -> &'static str {
    let (hints, shortest) = if focused {
        (
            vec![
                "←↑↓→ move · enter inside · space fold · a allow · d deny · n note · c cancel · h handover   [ ] switch · esc all · q",
                "←↑↓→ move · space fold · a allow · d deny · n note · c cancel · h handover   [ ] switch · esc all · q",
                "←↑↓→ move · a allow · d deny · n note · c cancel · h handover   [ ] switch · esc all · q",
                "←↑↓→ · a/d/n answer · c cancel · h handover  [ ] switch · esc all · q",
                "a/d/n · c · h · [ ] switch · esc all · q",
            ],
            "[ ] switch · esc all",
        )
    } else {
        (
            vec![
                "g graph · w tree · t timeline · s stats · k asks · b board · f focus  ←↑↓→ · enter detail · c cancel · h handover · q",
                "g graph · w tree · t timeline · s stats · k asks · b board · f focus  ←↑↓→ · enter · c cancel · h handover · q",
                "g/w/t/s/k/b view · f focus · ←↑↓→ · enter · c cancel · h handover · q",
            ],
            "g w t s k b · f focus · q quit",
        )
    };
    hints
        .into_iter()
        .find(|hints| columns(hints) <= width)
        .unwrap_or(shortest)
}

/// A buffer as plain text, one line per row, without trailing spaces.
pub fn text_of(buf: &Buffer) -> String {
    let area = buf.area;
    (area.y..area.bottom())
        .map(|y| {
            let mut row = String::new();
            let mut covered = 0;
            for x in area.x..area.right() {
                let symbol = buf[(x, y)].symbol();
                // The cells a wide character covers hold nothing of their own.
                if covered == 0 {
                    row.push_str(symbol);
                    covered = columns(symbol).saturating_sub(1);
                } else {
                    covered -= 1;
                }
            }
            format!("{}\n", row.trim_end())
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;
    use serde_json::Value;

    use super::*;
    use crate::top::state::tests::*;
    use crate::top::state::{LimitsRow, TaskRow, Update, WorkerRow};

    fn on(mut w: WorkerRow, model: &str) -> WorkerRow {
        w.model = Some(model.into());
        w
    }

    /// A lead with two children, one of them waiting, one handed the other's task. The lead
    /// runs a plain model id, pi one with a provider prefix, and codex has named none.
    pub(in crate::top) fn scene() -> App {
        let mut workers = vec![
            spent(
                running(
                    worker("claude.fleetos.w1", "human", 0),
                    "task-lead-0001",
                    "busy",
                ),
                40_000,
            ),
            spent(worker("pi.fleetos.w1", "claude.fleetos.w1", 1), 5_000),
            running(
                worker("codex.fleetos.w1", "claude.fleetos.w1", 2),
                "task-next-0002",
                "awaiting_approval",
            ),
        ];
        workers[0] = on(workers[0].clone(), "claude-sonnet-5-5");
        workers[1] = on(workers[1].clone(), "opencode-go/claude-haiku-5-5");
        let task = |id: &str, worker: &str, from: Option<&str>, secs: i64| TaskRow {
            id: id.into(),
            worker: worker.into(),
            prompt: format!("Prompt of {id}\nsecond line"),
            state: "running".into(),
            handed_from: from.map(str::to_owned),
            check: None,
            created_at: at(secs),
            ..TaskRow::default()
        };
        let spawned = |seq: i64, name: &str, secs: i64| {
            event(
                seq,
                secs,
                name,
                "",
                "spawned",
                json!({ "started_at": at(secs), "cwd": "/w" }),
            )
        };
        let events = vec![
            spawned(1, "claude.fleetos.w1", 0),
            spawned(2, "pi.fleetos.w1", 1),
            spawned(3, "codex.fleetos.w1", 2),
            event(
                4,
                60,
                "claude.fleetos.w1",
                "task-lead-0001",
                "started",
                Value::Null,
            ),
            event(
                5,
                61,
                "pi.fleetos.w1",
                "task-old-0000",
                "started",
                Value::Null,
            ),
            event(
                6,
                90,
                "pi.fleetos.w1",
                "task-old-0000",
                "turn_ended",
                json!({ "outcome": "cancelled", "usage": { "input_tokens": 5000, "output_tokens": 0, "cached_tokens": 0 } }),
            ),
            event(
                7,
                600,
                "codex.fleetos.w1",
                "task-next-0002",
                "started",
                Value::Null,
            ),
            event(
                8,
                900,
                "codex.fleetos.w1",
                "task-next-0002",
                "approval_needed",
                json!({ "request_id": "r1", "held_by_policy": "matched hold rule: git push", "tool": "Bash", "detail": "{\"command\":\"git push\"}" }),
            ),
        ];
        let watched = vec![
            event(
                9,
                62,
                "claude.fleetos.w1",
                "task-lead-0001",
                "tool",
                json!({ "name": "Bash", "detail": "{\"command\":\"cargo test\"}" }),
            ),
            event(
                10,
                63,
                "claude.fleetos.w1",
                "task-lead-0001",
                "tool",
                json!({ "name": "Read", "detail": "{\"file_path\":\"/w/src/lib.rs\"}" }),
            ),
        ];
        let mut app = App::new("mac".into(), time::UtcOffset::UTC);
        app.apply(
            Update {
                workers,
                limits: None,
                stats: None,
                peers: Vec::new(),
                approvals: vec![approval("r1", "codex.fleetos.w1", "git push origin main")],
                tasks: Some(vec![
                    task("task-lead-0001", "claude.fleetos.w1", None, 59),
                    task("task-old-0000", "pi.fleetos.w1", None, 60),
                    task(
                        "task-next-0002",
                        "codex.fleetos.w1",
                        Some("task-old-0000"),
                        91,
                    ),
                ]),
                events,
                tools: Vec::new(),
                watched: Some(("task-lead-0001".into(), true, watched)),
                asks: Vec::new(),
            },
            0,
        );
        app.selected = Some(NodeId::Worker("claude.fleetos.w1".into()));
        app
    }

    /// The scene with the lead's done check running for 78 s of its 19 minute task.
    pub(in crate::top) fn checking_scene() -> App {
        let mut app = scene();
        app.workers[0].state = "checking".into();
        let check = event(
            11,
            1122,
            "claude.fleetos.w1",
            "task-lead-0001",
            "checking",
            json!({ "command": "cargo test" }),
        );
        let history = app.history.get_mut("claude.fleetos.w1");
        history.expect("the lead's history").apply(&check);
        app
    }

    /// 20 minutes after the test's start.
    pub(in crate::top) fn now() -> i64 {
        ms(1200)
    }

    pub(in crate::top) fn render(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|f| {
                draw(f, app, now());
            })
            .expect("draw");
        text_of(terminal.backend().buffer())
    }

    /// The frame, and what it showed of the requests, as the live screen keeps it.
    pub(in crate::top) fn look(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        let mut seen = Seen::new();
        terminal
            .draw(|f| seen = draw(f, app, now()))
            .expect("draw");
        app.seen = seen;
        text_of(terminal.backend().buffer())
    }

    pub(in crate::top) fn has(frame: &str, line: &str) {
        assert!(
            frame.lines().any(|l| l.contains(line)),
            "no {line:?} in\n{frame}"
        );
    }

    #[test]
    fn the_tree_times_each_state_and_shows_the_task_total_where_it_fits() {
        let app = checking_scene();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
        terminal
            .draw(|f| {
                draw(f, &app, now());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let wide = text_of(buffer);
        has(&wide, "◐ checking 1m18s · task 19m");
        has(&wide, "⏸ waiting on you 5m00s · task 10m");
        // The total is dimmed and the state is not.
        let (row, line) = wide
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("checking 1m18s"))
            .expect("the lead's row");
        let dimmed = |what: &str| {
            let x = columns(&line[..line.find(what).expect("on the row")]);
            buffer[(x as u16, row as u16)].modifier.contains(Modifier::DIM)
        };
        assert!(dimmed("task 19m"), "{wide}");
        assert!(!dimmed("checking"), "{wide}");

        let narrow = render(&app, 80, 40);
        has(&narrow, "◐ checking 1m18s ");
        has(&narrow, "⏸ waiting on you 5m00s ");
        assert!(!narrow.contains("· task"), "{narrow}");

        // Busy for as long as the task has run: one time says both.
        let busy = render(&scene(), 120, 40);
        has(&busy, "● busy 19m00s ");
        assert!(!busy.contains("busy 19m00s · task"), "{busy}");
    }

    #[test]
    fn graph_cards_time_each_state_and_show_the_task_total() {
        let mut app = checking_scene();
        app.view = View::Graph;
        let frame = render(&app, 140, natural_height(&app, 140, now()));
        has(&frame, "│ ◐ checking 1m18s · task 19m");
        has(&frame, "│ ⏸ waiting on you 5m00s · task 10m");
        assert!(!frame.contains("busy 19m00s · task"), "{frame}");
    }

    #[test]
    fn the_tree_frame_has_every_card() {
        let app = scene();
        let frame = render(&app, 100, natural_height(&app, 100, now()));
        has(&frame, "╭─ FleetOS ─ mac ─");
        has(&frame, "3 workers live · 1 waiting on you · 45.0k tokens");
        has(&frame, "╭─ tree · who supervises whom ─");
        has(&frame, "  ▾ • human");
        has(&frame, "› └─ ▾ ✻ claude.fleetos.w1");
        has(&frame, "● busy 19m00s");
        has(&frame, "├─   π pi.fleetos.w1");
        has(&frame, "○ idle");
        has(&frame, "⏸ waiting on you 5m00s");
        has(&frame, "⇠ handed over from pi.fleetos.w1");
        has(&frame, "╭─ ⏸ ◆ codex.fleetos.w1 wants to run ─");
        has(&frame, "held: matched hold rule: git push ─╮");
        has(&frame, "│ git push origin main");
        has(&frame, "a allow · d deny · n note │");
        has(
            &frame,
            "╭─ task task-lead-0001 · claude-sonnet-5-5 · Prompt of task-lead-0001 ─",
        );
        // The model has a column of its own after the name.
        let column = |name: &str, model: &str| {
            let row = frame
                .lines()
                .find(|l| l.contains(name) && l.contains(model))
                .unwrap_or_else(|| panic!("no {model} beside {name} in\n{frame}"));
            columns(&row[..row.find(model).expect("model")])
        };
        let at = column("✻ claude.fleetos.w1", "claude-sonnet-5-5  ● busy");
        assert_eq!(column("π pi.fleetos.w1", "claude-haiku-5-5   ○ idle"), at);
        assert_eq!(column("◆ codex.fleetos.w1", "default            ⏸ waiting"), at);
        assert!(!frame.contains("opencode-go"), "{frame}");
        // A frame of its natural height shows every event and no empty row.
        has(&frame, "10:00:00  spawned");
        assert!(
            !frame.lines().any(|l| l.trim_matches(['│', ' ']).is_empty()),
            "{frame}"
        );
        has(&frame, "10:01:02  tool          Bash cargo test");
        has(&frame, "10:01:03  tool          Read src/lib.rs");
        has(
            &frame,
            "g/w/t/s/k/b view · f focus · ←↑↓→ · enter · c cancel · h handover · q",
        );
        assert!(!frame.contains("second line"), "{frame}");
        // Newest last.
        assert!(frame.find("cargo test") < frame.find("src/lib.rs"));
    }

    #[test]
    fn an_asks_activity_is_its_turns_last_event_else_its_progress() {
        use crate::top::state::{Answering, AskRow};
        let mut ask = AskRow::default();
        assert_eq!(ask_activity(&ask).0, "");
        ask.progress = Some("12 of 16 laws".into());
        assert_eq!(ask_activity(&ask).0, "progress: 12 of 16 laws");
        // A woken turn's own events win over a progress line.
        ask.answering = Some(Answering {
            for_s: 240,
            quiet_s: Some(12),
            doing: Some("Read: laws.md".into()),
        });
        assert_eq!(ask_activity(&ask).0, "quiet 12s · Read: laws.md");
        // A one-shot turn reports no events: only how long it has run.
        ask.answering = Some(Answering {
            for_s: 1778,
            quiet_s: None,
            doing: None,
        });
        assert_eq!(ask_activity(&ask).0, "running 29m");
    }

    #[test]
    fn at_80_columns_nothing_important_is_lost_and_narrower_still_draws() {
        let app = scene();
        let frame = render(&app, 80, natural_height(&app, 80, now()));
        assert!(frame.lines().all(|l| columns(l) <= 80), "{frame}");
        has(&frame, "1 waiting on you");
        has(&frame, "⏸ waiting on you 5m00s");
        has(&frame, "40.0k");
        has(&frame, "⇠ handed over from pi.fleetos.w1");
        has(&frame, "a allow · d deny · n note");
        has(&frame, "c cancel · h handover · q");
        has(&frame, "claude-sonne…  ● busy 19m00s");
        for view in [View::Tree, View::Graph, View::Timeline] {
            let mut app = scene();
            app.view = view;
            for width in [0, 1, 5, 12, 24, 40, 60] {
                for height in [0, 1, 4, 8, 14, 30] {
                    render(&app, width, height);
                }
            }
        }
        let narrow = render(&app, 40, 24);
        has(&narrow, "3 live · 1 waiting · 45.0k tok");
        has(&narrow, "a/d/n");
        has(&narrow, "q quit");
    }

    #[test]
    fn every_view_shows_depth_and_full() {
        for view in [View::Tree, View::Graph, View::Timeline] {
            let mut app = scene();
            app.view = view;
            app.workers[1].depth = 2;
            app.workers[2].depth = 2;
            let frame = render(&app, 100, natural_height(&app, 100, now()));
            // Without the daemon's limits there is nothing to measure against.
            assert!(!frame.contains("depth") && !frame.contains("full"), "{frame}");
            app.limits = Some(LimitsRow {
                max_depth: 3,
                max_workers_per_supervisor: 2,
                max_workers: 10,
                ..LimitsRow::default()
            });
            let frame = render(&app, 100, natural_height(&app, 100, now()));
            println!("{frame}");
            has(&frame, "3 of 10 workers");
            assert_eq!(frame.matches("depth 2 of 3").count(), 2, "{frame}");
            // The lead has both of its two; the human has one.
            assert_eq!(frame.matches("full").count(), 1, "{frame}");
            for width in [0, 1, 12, 40, 60, 80] {
                for height in [0, 4, 14, 30] {
                    render(&app, width, height);
                }
            }
        }
    }

    #[test]
    fn the_focus_header_shows_a_daily_budget_as_of_today() {
        let mut app = scene();
        app.focus = Some("human".into());
        for worker in &mut app.workers {
            worker.root = "human".into();
        }
        app.limits = Some(LimitsRow {
            max_depth: 3,
            max_workers_per_supervisor: 6,
            max_workers: 10,
            subtree_token_budget: Some(50_000),
            budget_window: Some("day".into()),
            subtree_tokens: [("human".to_owned(), 45_000)].into(),
        });
        let frame = render(&app, 100, natural_height(&app, 100, now()));
        has(&frame, "45.0k tokens · subtree budget 45.0k of 50.0k today");
        let narrow = render(&app, 80, natural_height(&app, 80, now()));
        has(&narrow, "3 live · 1 waiting · 45.0k tok · budget 45.0k of 50.0k today");
        // A budget of all time, as a daemon from before the daily one has, is of no day.
        for window in [Some("total".to_owned()), None] {
            app.limits.as_mut().expect("limits").budget_window = window;
            let frame = render(&app, 100, natural_height(&app, 100, now()));
            has(&frame, "subtree budget 45.0k of 50.0k");
            assert!(!frame.contains("today"), "{frame}");
        }
    }

    #[test]
    fn the_stats_view_is_a_card_for_each_part_of_the_report() {
        let mut app = scene();
        app.approvals.clear();
        app.view = View::Stats;
        // Until the report is read, one card says so.
        let waiting = render(&app, 80, natural_height(&app, 80, now()));
        has(&waiting, "╭─ stats ─");
        has(&waiting, "│ no stats from fleetosd");
        app.stats = Some(crate::stats::tests::report());
        for width in [80, 100] {
            let frame = render(&app, width, natural_height(&app, width, now()));
            println!("{frame}");
            for title in [
                "╭─ asks · time from ask to reply ─",
                "╭─ wakes · time of the woken turn ─",
                "╭─ tasks · run time ─",
                "╭─ approvals ─",
                "╭─ tokens · by kind and model, and under each top supervisor ─",
                "╭─ refusals by limit ─",
            ] {
                has(&frame, title);
            }
            has(&frame, " last 1h ─╮");
            // Whole lines, none cut, at 80 columns too.
            assert!(!frame.contains("… │"), "{frame}");
            has(
                &frame,
                "│ woken      4 asked ·     2 answered ·    1 errors · p50  51.0s · p95  1m24s",
            );
            has(
                &frame,
                "│ pi opencode-go/claude-haiku…  12.0k in ·   8.5k out ·  50.0k cached ·      - ",
            );
            has(&frame, "│ run p50 3m05s · p95 1h06m · queued p50 30ms");
            has(&frame, "│ hop 0 · depth 1 · supervisor 0 · machine 0 · budget 2");
            // The other views' card gives way to these, and no row starts with a colored bar.
            assert!(!frame.contains("who supervises whom"), "{frame}");
            assert!(!frame.contains('█') && !frame.contains('▌'), "{frame}");
        }
        // The waiting request keeps its card above the keys.
        let asking = {
            let mut asking = scene();
            asking.view = View::Stats;
            asking.stats = app.stats.clone();
            render(&asking, 80, natural_height(&asking, 80, now()))
        };
        has(&asking, "wants to run");
        has(&asking, "╭─ refusals by limit ─");
        for width in [0, 1, 12, 40, 60, 80] {
            for height in [0, 4, 14, 30] {
                render(&app, width, height);
            }
        }
    }

    #[test]
    fn s_opens_the_stats_view_and_the_other_view_keys_leave_it() {
        let mut app = scene();
        app.key(KeyCode::Char('s').into(), now());
        assert_eq!(app.view, View::Stats);
        // The tree is not on screen: the space bar folds nothing of it.
        app.key(KeyCode::Char(' ').into(), now());
        assert!(app.collapsed.is_empty());
        app.key(KeyCode::Char('w').into(), now());
        assert_eq!(app.view, View::Tree);
        // Focused, `s` is no view key.
        app.focus = Some("human".into());
        app.key(KeyCode::Char('s').into(), now());
        assert_eq!(app.view, View::Tree);
    }

    #[test]
    fn a_long_hold_reason_gives_way_to_the_title() {
        let mut app = scene();
        let why = format!("matched hold rule: {}", r"\bgit\s+".repeat(20));
        app.held.insert("r1".into(), why);
        for width in [80, 100] {
            let frame = render(&app, width, 30);
            has(&frame, "╭─ ⏸ ◆ codex.fleetos.w1 wants to run ─");
            has(&frame, "held: matched hold rule:");
            has(&frame, "… ─╮");
        }
    }

    #[test]
    fn a_folded_branch_keeps_one_summary_line() {
        let mut app = scene();
        press(&mut app, KeyCode::Left, 0);
        let frame = render(&app, 100, 30);
        has(&frame, "› └─ ▸ ✻ claude.fleetos.w1");
        has(&frame, "⏸ 2 workers, 1 waiting · 45.0k");
        assert!(!frame.contains("π pi.fleetos.w1  "), "{frame}");
        // The waiting child's request still shows.
        has(&frame, "codex.fleetos.w1 wants to run");

        press(&mut app, KeyCode::Char('g'), 0);
        let frame = render(&app, 100, 30);
        has(&frame, "╭› ✻ ▸ claude.fleetos.w1 ─");
        has(&frame, "│ 2 workers, 1 waiting · 45.0k");
    }

    #[test]
    fn the_graph_draws_cards_arrows_and_handovers() {
        let mut app = scene();
        app.view = View::Graph;
        let frame = render(&app, 100, natural_height(&app, 100, now()));
        has(&frame, "╭─ • human ─");
        has(&frame, "╭› ✻ claude.fleetos.w1 ─");
        has(&frame, "╭─ π pi.fleetos.w1 ─");
        has(&frame, "╭─ ◆ codex.fleetos.w1 ─");
        has(&frame, "│ ● busy 19m00s");
        has(&frame, "│ ⏸ waiting on you 5m00s");
        has(&frame, "│ █  5.0k");
        // The model is on its own line under the state, dimmed.
        let rows: Vec<&str> = frame.lines().collect();
        let state = rows
            .iter()
            .position(|l| l.contains("│ ● busy 19m00s"))
            .expect("the lead's state");
        assert!(rows[state + 1].contains("│ claude-sonnet-5-5 "), "{frame}");
        has(&frame, "│ claude-haiku-5-5 ");
        has(&frame, "│ default ");
        assert!(!frame.contains("opencode-go"), "{frame}");
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).expect("terminal");
        terminal
            .draw(|f| {
                draw(f, &app, now());
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let (x, y) = text_of(buf)
            .lines()
            .enumerate()
            .find_map(|(y, l)| {
                let at = l.find("│ claude-haiku")?;
                Some((columns(&l[..at]) as u16 + 2, y as u16))
            })
            .expect("pi's model");
        assert!(buf[(x, y)].modifier.contains(Modifier::DIM));
        has(&frame, "▼");
        has(&frame, "▲");
        has(&frame, "┈┈┈");

        // Too wide for the screen: the view follows the selection.
        app.selected = Some(NodeId::Worker("codex.fleetos.w1".into()));
        let right = render(&app, 40, 30);
        has(&right, "› ◆ codex.fleetos.w1");
        assert!(!right.contains("π pi.fleetos.w1 ─"), "{right}");
        app.selected = Some(NodeId::Worker("pi.fleetos.w1".into()));
        has(&render(&app, 40, 30), "› π pi.fleetos.w1");
    }

    #[test]
    fn a_long_model_id_is_cut_to_its_card_and_column() {
        let mut app = scene();
        let long = "provider/claude-sonnet-4-5-20250929-thinking-extended-context";
        app.workers[0].model = Some(long.into());
        app.view = View::Graph;
        let frame = render(&app, 100, natural_height(&app, 100, now()));
        // The card grows to its widest, 40 columns: 36 for the text between its margins.
        has(&frame, "│ claude-sonnet-4-5-20250929-thinking… │");
        assert!(!frame.contains("provider/"), "{frame}");

        app.view = View::Tree;
        let frame = render(&app, 100, natural_height(&app, 100, now()));
        // The column stops at 24, or sooner when the names need the room.
        has(&frame, "claude-sonnet-4-5-20250…  ● busy");
        has(&frame, "● busy 19m00s");
        has(&frame, "40.0k");
        assert!(frame.lines().all(|l| columns(l) <= 100), "{frame}");
    }

    #[test]
    fn the_timeline_has_a_row_per_worker_and_a_legend() {
        let mut app = scene();
        app.view = View::Timeline;
        let frame = render(&app, 100, 24);
        let row = |name: &str| {
            frame
                .lines()
                .find(|l| l.contains(&format!("{name}  ")) && !l.contains("wants"))
                .unwrap_or_else(|| panic!("no row for {name} in\n{frame}"))
                .to_owned()
        };
        // The window starts 10 minutes before any spawn, so every row starts blank.
        let lead = row("claude.fleetos.w1");
        assert!(lead.contains("claude.fleetos.w1       "), "{lead}");
        assert!(
            lead.contains('░') && lead.contains('█') && !lead.contains('▒'),
            "{lead}"
        );
        let waiting = row("codex.fleetos.w1");
        assert!(waiting.ends_with("▒▒ │"), "{waiting}");
        has(&frame, "-30m");
        has(&frame, "-15m");
        has(&frame, "now");
        has(&frame, "█ busy or checking  ▒ waiting on approval  ░ idle");
    }

    #[test]
    fn a_closed_detail_card_keeps_its_frame_and_one_line() {
        let mut app = scene();
        app.detail_open = false;
        let frame = render(&app, 100, natural_height(&app, 100, now()));
        has(&frame, "╭─ task task-lead-0001 · claude-sonnet-5-5 · Prompt");
        has(
            &frame,
            "▸ 3 events · enter opens · last tool Read src/lib.rs",
        );
        assert!(!frame.contains("cargo test"), "{frame}");
    }

    #[test]
    fn prompts_and_a_missing_daemon_show() {
        let mut app = scene();
        look(&mut app, 100, 30);
        press(&mut app, KeyCode::Char('n'), 10_000);
        press(&mut app, KeyCode::Char('n'), 10_000);
        press(&mut app, KeyCode::Char('o'), 10_000);
        has(
            &render(&app, 100, 30),
            "deny codex.fleetos.w1, note (enter sends, esc): no▏",
        );
        press(&mut app, KeyCode::Esc, 10_000);
        press(&mut app, KeyCode::Char('c'), 10_000);
        has(
            &render(&app, 100, 30),
            "cancel task task-lead-0001 on claude.fleetos.w1? y/n",
        );
        has(
            &render(&app, 49, 30),
            "cancel the task on claude.fleetos.w1? y/n",
        );

        let mut app = App::new("mac".into(), time::UtcOffset::UTC);
        app.link = Link::Offline("cannot reach fleetosd".into());
        let frame = render(&app, 80, 20);
        has(&frame, "no daemon, retrying: cannot reach fleetosd");
        has(&frame, "waiting for fleetosd");
    }

    /// Codex asks for `command`; the selection is on the lead.
    fn asking(command: &str) -> App {
        let mut app = scene();
        app.approvals = vec![approval("r1", "codex.fleetos.w1", command)];
        app
    }

    /// Fits the approval card at 120 columns, not at 60.
    const PUSH: &str = "git push --force-with-lease origin fleetos/claude.fleetos.w1:release";

    #[test]
    fn what_a_may_answer_follows_what_each_size_shows() {
        use Sight::{Cut, Hidden, Whole};
        // 39 columns: more than the approval card has at 60, less than the focus panel's row.
        let short = "git push --force-with-lease origin main".to_owned();
        let huge = format!("echo {}", "y".repeat(700));
        const SIZES: [(u16, u16); 6] =
            [(60, 8), (60, 10), (60, 30), (120, 8), (120, 10), (120, 30)];
        // What each size shows on the approval card, on the focused card and read whole.
        for (command, shown) in [
            (
                short,
                [
                    [Cut, Cut, Cut, Whole, Whole, Whole],
                    [Whole; 6],
                    [Whole; 6],
                ],
            ),
            // The focus panel wraps a held command: whole where all of its rows fit.
            (
                PUSH.to_owned(),
                [
                    [Cut, Cut, Cut, Whole, Whole, Whole],
                    [Cut, Cut, Whole, Cut, Whole, Whole],
                    [Whole; 6],
                ],
            ),
            (
                huge,
                [
                    [Cut; 6],
                    [Cut, Cut, Cut, Cut, Cut, Whole],
                    [Cut, Cut, Whole, Cut, Whole, Whole],
                ],
            ),
        ] {
            for (view, wanted) in ["tree", "focus", "detail"].into_iter().zip(shown) {
                for ((width, height), wanted) in SIZES.into_iter().zip(wanted) {
                    let mut app = asking(&command);
                    app.selected = Some(NodeId::Worker("codex.fleetos.w1".into()));
                    match view {
                        "focus" => {
                            press(&mut app, KeyCode::Char('f'), 0);
                        }
                        "detail" => app.reading = Some("r1".into()),
                        _ => {}
                    }
                    let frame = look(&mut app, width, height);
                    let sight = app.seen.get("r1").copied().unwrap_or(Hidden);
                    let at = format!("{view} {width}x{height}\n{frame}");
                    assert_eq!(sight, wanted, "{at}");
                    let allowed = press(&mut app, KeyCode::Char('a'), now()).is_some();
                    assert_eq!(allowed, wanted == Whole, "{at}");
                    let denied = press(&mut app, KeyCode::Char('d'), now()).is_some();
                    assert_eq!(denied, wanted != Hidden, "{at}");
                }
            }
        }
    }

    #[test]
    fn at_any_size_whole_means_all_of_the_command_is_in_the_frame() {
        let long = format!("{PUSH} && echo 休息好 ⚠️ done");
        for view in ["tree", "graph", "timeline", "focus", "inside", "detail"] {
            let mut app = asking(&long);
            app.view = match view {
                "graph" => View::Graph,
                "timeline" => View::Timeline,
                _ => View::Tree,
            };
            app.selected = Some(NodeId::Worker("codex.fleetos.w1".into()));
            if view == "focus" {
                app.focus = Some("human".into());
            }
            if view == "inside" {
                app.inside = Some(NodeId::Worker("codex.fleetos.w1".into()));
            }
            if view == "detail" {
                app.reading = Some("r1".into());
            }
            let wanted: String = request::one_row(&app.approvals[0], Some("/w"))
                .split_whitespace()
                .collect();
            let mut wholes = 0;
            for width in 0..=130 {
                for height in 0..=32 {
                    let frame = look(&mut app, width, height);
                    if app.seen.get("r1") != Some(&Sight::Whole) {
                        continue;
                    }
                    wholes += 1;
                    // Beside the graph, the focus panel is what is right of where the two
                    // cards meet; the graph's text would come between its wrapped lines.
                    let panel: String = frame
                        .lines()
                        .map(|l| l.rsplit_once("││").map_or(l, |(_, right)| right))
                        .collect::<Vec<_>>()
                        .join("\n");
                    // Without the borders and spaces, wrapped lines read as one text. The
                    // second cell of a wide character is empty in the text.
                    let flat: String = panel
                        .chars()
                        .filter(|c| !c.is_whitespace() && !"│╭╮╰╯─".contains(*c))
                        .collect();
                    // `⚠️` is two characters, the second shown as its escape.
                    assert!(flat.contains(&wanted), "{view} {width}x{height}\n{frame}");
                }
            }
            assert!(wholes > 0, "{view} never shows it whole");
        }
    }

    #[test]
    fn a_refused_allow_says_why_and_enter_shows_the_whole_request() {
        let command = format!("echo start\n{} && rm -r build", "x".repeat(150));
        let mut app = asking(&command);
        // The shortened copy the daemon also sends is not what is judged or shown.
        app.approvals[0].detail = r#"{"command":"echo start..."#.into();
        let frame = look(&mut app, 100, 30);
        has(&frame, "│ echo start⏎xxxx");
        assert_eq!(press(&mut app, KeyCode::Char('a'), now()), None);
        has(
            &look(&mut app, 100, 30),
            "allow needs the whole command on screen: widen the terminal or press enter for detail",
        );
        has(&look(&mut app, 60, 30), "allow needs the whole command: press enter");

        press(&mut app, KeyCode::Enter, now());
        let frame = look(&mut app, 62, 12);
        has(&frame, "╭─ ⏸ ◆ codex.fleetos.w1 wants to run");
        has(&frame, "│ echo start");
        has(&frame, "&& rm -r build");
        has(
            &frame,
            "a allow · d deny · n note   enter or esc back · q quit",
        );
        assert!(!frame.contains("who supervises whom"), "{frame}");
        assert_eq!(app.seen.get("r1"), Some(&Sight::Whole), "{frame}");
        has(&look(&mut app, 40, 20), "a/d/n · esc back · q");

        // Too small even for this view: allow stays refused, and says where it can be done.
        let frame = look(&mut app, 60, 5);
        has(&frame, "more lines");
        assert_eq!(press(&mut app, KeyCode::Char('a'), now()), None);
        has(&look(&mut app, 60, 5), "too big to allow here: run fleetos approve");
        look(&mut app, 100, 12);
        assert!(press(&mut app, KeyCode::Char('a'), now()).is_some());
    }

    #[test]
    fn worker_text_cannot_drive_the_terminal() {
        let mut app = scene();
        app.approvals = vec![approval("r1", "codex.fleetos.w1", "echo \u{1b}[2J\u{7}done")];
        let frame = render(&app, 100, 30);
        assert!(!frame.contains(['\u{1b}', '\u{7}']), "{frame}");
    }

    #[test]
    fn supervisor_models_show_in_tree_graph_and_focus_header() {
        use crate::top::state::PeerRow;

        let mut app = App::new("mac".into(), time::UtcOffset::UTC);
        app.apply(
            Update {
                workers: vec![
                    on(worker("pi.home.w1", "claude.home.1", 0), "claude-haiku-5-5"),
                    worker("agy.home.w1", "codex.home.1", 1),
                    worker("claude.cli.w1", "human", 2),
                ],
                peers: vec![
                    PeerRow {
                        name: "claude.home.1".into(),
                        model: Some("anthropic/claude-opus-5-5".into()),
                    },
                    PeerRow {
                        name: "codex.home.1".into(),
                        model: None,
                    },
                ],
                ..Update::default()
            },
            0,
        );

        let tree = render(&app, 100, natural_height(&app, 100, now()));
        let row = |name: &str| {
            tree.lines()
                .find(|l| l.contains(name))
                .unwrap_or_else(|| panic!("no row for {name} in\n{tree}"))
                .to_owned()
        };
        assert!(row("✻ claude.home.1").contains("claude-opus-5-5"), "{tree}");
        assert!(!tree.contains("anthropic/"), "{tree}");
        assert!(row("◆ codex.home.1").contains("unknown"), "{tree}");
        assert!(!row("• human").contains("unknown"), "{tree}");

        app.view = View::Graph;
        let graph = render(&app, 100, natural_height(&app, 100, now()));
        let rows: Vec<&str> = graph.lines().collect();
        let sup = rows
            .iter()
            .position(|l| l.contains("╭─ ✻ claude.home.1 ─"))
            .expect("claude supervisor card");
        assert!(rows[sup + 1].contains("│ supervisor "), "{graph}");
        assert!(rows[sup + 2].contains("│ claude-opus-5-5 "), "{graph}");
        assert!(rows[sup + 3].contains("│ 1 worker"), "{graph}");
        has(&graph, "│ unknown ");

        app.focus = Some("claude.home.1".into());
        let focused = render(&app, 100, natural_height(&app, 100, now()));
        has(&focused, "focus: ✻ claude.home.1 · claude-opus-5-5 · 1 of 3");

        app.focus = Some("codex.home.1".into());
        let focused_unknown = render(&app, 100, natural_height(&app, 100, now()));
        has(&focused_unknown, "focus: ◆ codex.home.1 · unknown · 2 of 3");

        app.focus = Some("human".into());
        let focused_human = render(&app, 100, natural_height(&app, 100, now()));
        has(&focused_human, "focus: • human · 3 of 3");
    }
}
