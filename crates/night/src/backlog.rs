//! Reads the owner's list of work (specs/night-shift.md R-001).
//!
//! The list comes as the owner has it, so the reader has to decide which level holds the items. It
//! leans towards one item too few rather than one too many: text that is not an entry of its own
//! stays in the entry above it, or goes with every item of its group as context, and is not lost.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::{Item, NightError, Result, other};

const TITLE_CHARS: usize = 100;

/// Read a backlog: Markdown (bullets, checkboxes, numbers, headings), plain lines or paragraphs,
/// JSON, or a table with a header (CSV, tabs, semicolons, a Markdown table).
///
/// Ids are 1..n in the list's order. Entries already ticked are left out; one that comes after a
/// ticked entry is free to start. Refused: an empty list, a dependency on an entry that is not
/// there, a cycle.
pub fn read(text: &str) -> Result<Vec<Item>> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let entries = match json(&text)? {
        Some(e) => e,
        None => match table(&text)? {
            Some(e) => e,
            None => markdown(&text),
        },
    };
    resolve(entries)
}

/// One entry of the list, before it has an id.
#[derive(Debug, Default)]
struct Entry {
    /// The number the owner gave it.
    label: Option<String>,
    done: bool,
    text: String,
    /// The group headings it stands under, and what they say of all their entries.
    context: Context,
    /// Entries named by a field rather than in the text.
    after: Vec<String>,
    /// Not an entry of the list itself: an open box below a ticked one.
    inner: bool,
}

#[derive(Debug, Clone, Default)]
struct Context {
    names: Vec<String>,
    prose: Vec<String>,
    done: bool,
}

// ---- dependencies and ids

fn resolve(entries: Vec<Entry>) -> Result<Vec<Item>> {
    let entries: Vec<Entry> = entries.into_iter().filter(|e| !e.text.trim().is_empty()).collect();
    if entries.is_empty() {
        return Err(other("the backlog is empty: no entry found in it"));
    }
    if entries.iter().all(|e| e.done) {
        let n = entries.len();
        return Err(other(format!("nothing to do: all {n} entries of the backlog are already ticked")));
    }
    // The numbers the owner sees: their own if they wrote any, else the place in the list.
    let own = entries.iter().any(|e| e.label.is_some());
    let mut names: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut place = 0;
    let mut shown = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let mut name = e.label.clone();
        if !e.inner {
            place += 1;
            if !own {
                name = Some(place.to_string());
            }
        }
        if let Some(n) = &name {
            names.entry(n.clone()).or_default().push(i);
        }
        shown.push(name);
    }
    let mut ids = vec![None; entries.len()];
    let mut next = 0;
    for (i, e) in entries.iter().enumerate() {
        if !e.done {
            next += 1;
            ids[i] = Some(next);
        }
    }

    let who = |i: usize| match &shown[i] {
        Some(n) => format!("entry {n} ({})", title(&entries[i].text)),
        None => format!("the entry \"{}\"", title(&entries[i].text)),
    };
    let mut items = Vec::new();
    let mut from = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let Some(id) = ids[i] else { continue };
        let mut after = Vec::new();
        for want in e.after.iter().cloned().chain(named_after(&e.text)) {
            let found = names.get(&want).map(Vec::as_slice).unwrap_or_default();
            // Numbers that start again in each group mean the entry of the same group.
            let near: Vec<usize> = found
                .iter()
                .copied()
                .filter(|&j| found.len() == 1 || entries[j].context.names == e.context.names)
                .collect();
            let on = match near.as_slice() {
                [one] => *one,
                [] if found.is_empty() => {
                    let hint = match (names.keys().next(), own) {
                        (Some(_), false) => format!("the list has entries 1 to {place}"),
                        _ => "no entry has that number".into(),
                    };
                    return Err(other(format!(
                        "{} comes after {want}, which is not in the backlog: {hint}. If {want} is not \
                         an entry of this list, write it in `backticks`",
                        who(i)
                    )));
                }
                _ => {
                    return Err(other(format!(
                        "{} comes after {want}, but {} entries have that number: number them apart",
                        who(i),
                        found.len()
                    )));
                }
            };
            if let Some(on) = ids[on]
                && !after.contains(&on)
            {
                after.push(on);
            }
        }
        after.sort_unstable();
        items.push(Item { id, title: title(&e.text), text: whole(e), after });
        from.push(i);
    }
    if let Some(ring) = cycle(&items) {
        let names: Vec<String> = ring.iter().map(|&id| who(from[id as usize - 1])).collect();
        return Err(other(if let [one] = names.as_slice() {
            format!("{one} comes after itself")
        } else {
            format!("these entries wait for each other, so none could start: {}", names.join(" after "))
        }));
    }
    Ok(items)
}

/// The items of one cycle, each coming after the next.
fn cycle(items: &[Item]) -> Option<Vec<u32>> {
    let mut left: BTreeMap<u32, &[u32]> = items.iter().map(|i| (i.id, i.after.as_slice())).collect();
    loop {
        let free: Vec<u32> = left
            .iter()
            .filter(|(_, after)| after.iter().all(|a| !left.contains_key(a)))
            .map(|(id, _)| *id)
            .collect();
        if free.is_empty() {
            break;
        }
        for id in free {
            left.remove(&id);
        }
    }
    let mut at = *left.keys().next()?;
    let mut path = Vec::new();
    loop {
        if let Some(start) = path.iter().position(|&p| p == at) {
            return Some(path.split_off(start));
        }
        path.push(at);
        at = *left[&at].iter().find(|a| left.contains_key(a))?;
    }
}

/// The entry with the names of its groups, for a worker that sees nothing else of the list.
fn whole(e: &Entry) -> String {
    let mut out = e.text.trim_end().to_string();
    if !e.context.names.is_empty() {
        out.push_str(&format!("\n\n(In the backlog under: {})", e.context.names.join(" > ")));
    }
    if !e.context.prose.is_empty() {
        out.push_str("\n\nThe backlog says, for this and the entries around it:\n\n");
        out.push_str(&e.context.prose.join("\n\n"));
    }
    out
}

static AFTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:(after|depends on|blocked by)(?:\s+(?:items?|entry|entries|tasks?))?\s*(:?)\s*)(#?)(\d+)").expect("a valid pattern")
});
static MORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(\s*(?:,\s*and\b|,|&|\band\b|\+)\s*)|(\s*(?:-|–|\bto\b)\s*))(#?)(\d+)").expect("a valid pattern")
});
static UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:%|(?:m?s|secs?|seconds?|m|mins?|minutes?|h|hours?|days?|weeks?|months?|years?|times|tries|attempts|retries|failures|[kmg]i?b)\b)",
    ).expect("a valid pattern")
});
static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`[^`\n]+`").expect("a valid pattern"));

/// The numbers an entry says it comes after. "retry after 3 seconds" and code are not that: a bare
/// number counts only in brackets, at the end of a line, or with a colon or a `#`.
fn named_after(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in lines(text).iter().filter(|l| !l.fenced) {
        let line = CODE.replace_all(line.raw, "``");
        let mut from = 0;
        while let Some(m) = AFTER.captures_at(&line, from) {
            let (all, first) = (m.get(0).expect("the whole match"), &m[4]);
            from = all.end();
            let mut nums = vec![first.to_string()];
            loop {
                let rest = &line[from..];
                let Some(n) = MORE.captures(rest) else { break };
                let end = from + n.get(0).expect("the whole match").end();
                // "after #3, 4 tests must pass": the 4 is not an entry.
                if n[3].is_empty() && !stops(&line[end..]) && MORE.captures(&line[end..]).is_none() {
                    break;
                }
                let last: u32 = nums.last().and_then(|n| n.parse().ok()).unwrap_or(0);
                match n[4].parse::<u32>() {
                    Ok(to) if n.get(2).is_some() && to > last && to - last < 1000 => {
                        nums.extend((last + 1..=to).map(|n| n.to_string()));
                    }
                    _ => nums.push(n[4].to_string()),
                }
                from = end;
            }
            let rest = &line[from..];
            let marked = !m[2].is_empty() || !m[3].is_empty();
            let before = line[..all.start()].trim_end();
            let bare = before.is_empty() || before.ends_with(['(', '[']) || !m[1].eq_ignore_ascii_case("after");
            let part = rest.starts_with(|c: char| c.is_alphanumeric() || c == '_')
                || (rest.starts_with(['.', ':', '/']) && rest[1..].starts_with(|c: char| c.is_ascii_digit()));
            if !part && !UNIT.is_match(rest) && (marked || (bare && stops(rest))) {
                out.extend(nums.into_iter().map(|n| match n.trim_start_matches('0') {
                    "" => n,
                    t => t.to_string(),
                }));
            }
        }
    }
    out
}

fn stops(rest: &str) -> bool {
    let rest = rest.trim_start();
    rest.is_empty() || rest.starts_with([')', ']', '.', ',', ';', ':'])
}

// ---- titles

static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!?\[([^\]]+)\]\([^)\s]+\)").expect("a valid pattern"));
static STRONG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*\*(\S(?:.*?\S)?)\*\*|\b__(\S(?:.*?\S)?)__\b|~~(\S(?:.*?\S)?)~~").expect("a valid pattern"));
static EMPH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|[\s(])\*([^\s*](?:[^*]*[^\s*])?)\*").expect("a valid pattern"));

fn plain_words(line: &str) -> String {
    let s = LINK.replace_all(line, "$1");
    let s = STRONG.replace_all(&s, "$1$2$3");
    let s = EMPH.replace_all(&s, "$1$2");
    s.replace('`', "").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title(text: &str) -> String {
    let first = text
        .lines()
        .find(|l| l.chars().any(char::is_alphanumeric) && !l.trim_start().starts_with("```"))
        .or_else(|| text.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or_default();
    let bare = match marker(first) {
        Some(m) => &first[m.text..],
        None => first.trim_start().trim_start_matches('#'),
    };
    let t = plain_words(bare);
    if t.chars().count() <= TITLE_CHARS {
        return t;
    }
    let cut: String = t.chars().take(TITLE_CHARS - 3).collect();
    let cut = match cut.rfind(' ') {
        Some(at) if at > cut.len() / 2 => &cut[..at],
        _ => &cut,
    };
    format!("{}...", cut.trim_end_matches([' ', ',', ';', ':']))
}

// ---- Markdown and plain text

#[derive(Debug, Clone, Copy)]
struct Line<'a> {
    raw: &'a str,
    /// In a code fence, its two ends included.
    fenced: bool,
}

impl Line<'_> {
    fn blank(&self) -> bool {
        !self.fenced && self.raw.trim().is_empty()
    }
    /// `---` and the like: a divider, not text.
    fn rule(&self) -> bool {
        let t: String = self.raw.split_whitespace().collect();
        !self.fenced && t.len() >= 3 && ["-", "*", "_"].iter().any(|c| t.replace(c, "").is_empty())
    }
}

static FENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:(?:[-*+]|\d+[.)])\s+(?:\[.\]\s+)?)?(`{3,}|~{3,})([^`]*)$").expect("a valid pattern"));

fn lines(text: &str) -> Vec<Line<'_>> {
    let mut out: Vec<Line> = text.lines().map(|raw| Line { raw, fenced: false }).collect();
    let mut i = 0;
    while i < out.len() {
        if let Some(m) = FENCE.captures(out[i].raw) {
            let open = m[1].to_string();
            let end = (i + 1..out.len()).find(|&j| {
                let t = out[j].raw.trim();
                t.len() >= open.len() && t.replace(&open[..1], "").is_empty()
            });
            // One that never closes would swallow the rest of the list: it is just a line.
            if let Some(end) = end {
                out[i..=end].iter_mut().for_each(|l| l.fenced = true);
                i = end;
            }
        }
        i += 1;
    }
    out
}

struct Marker {
    /// Columns before the marker, and before the text after it.
    indent: usize,
    content: usize,
    /// Where the text starts, in bytes.
    text: usize,
    number: Option<String>,
    ticked: Option<bool>,
}

static MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\s*)(?:(?:[-*+•‣◦–]|(\d{1,9})[.)])(?:\s+|$)(?:\[([ xX✓✔])\](?:\s+|$))?|\[([ xX✓✔])\]\s+)").expect("a valid pattern")
});

fn marker(line: &str) -> Option<Marker> {
    let m = MARKER.captures(line)?;
    let tick = m.get(3).or(m.get(4)).map(|t| t.as_str() != " ");
    Some(Marker {
        indent: columns(&m[1]),
        content: columns(&m[1]) + 2,
        text: m.get(0).expect("the whole match").end(),
        number: m.get(2).map(|n| match n.as_str().trim_start_matches('0') {
            "" => "0".into(),
            n => n.into(),
        }),
        ticked: tick,
    })
}

fn columns(s: &str) -> usize {
    s.chars().take_while(|c| c.is_whitespace()).map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

/// `line` without its first `width` columns of white space.
fn dedent(line: &str, width: usize) -> &str {
    let mut col = 0;
    for (at, c) in line.char_indices() {
        if col >= width || !c.is_whitespace() {
            return &line[at..];
        }
        col += if c == '\t' { 4 } else { 1 };
    }
    ""
}

fn join(lines: &[Line], width: usize) -> String {
    let s: Vec<&str> = lines.iter().map(|l| dedent(l.raw, width)).collect();
    s.join("\n").trim_matches('\n').trim_end().to_string()
}

#[derive(Debug, Default)]
struct Section<'a> {
    level: usize,
    title: &'a str,
    body: Vec<Line<'a>>,
    /// Everything below the heading, its subsections included.
    all: Vec<Line<'a>>,
    children: Vec<Section<'a>>,
}

static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ {0,3}(#{1,6})\s+(.*?)(?:\s+#+)?\s*$").expect("a valid pattern"));
static BOX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[([ xX✓✔])\]\s+").expect("a valid pattern"));
static NUMBERED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:item|task|issue|ticket|story)\s+#?(\d+)\b|#(\d+)\b|(\d+(?:\.\d+)*)[.):]?)(?:\s*[-–—:.)]\s+|\s+)").expect("a valid pattern")
});
static NUMBER_DOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+(?:[.):]\s|\s*[-–—]\s|\.\d+)").expect("a valid pattern"));

/// A heading's own number: `## 3. Fix it`, `## Task 3: fix it`, `## #3 fix it`; not `## 3 bugs`.
fn heading_number(title: &str) -> Option<String> {
    let title = BOX.replace(title, "");
    let m = NUMBERED.captures(&title)?;
    if m.get(3).is_some() && !NUMBER_DOT.is_match(&title) {
        return None;
    }
    m.get(1).or(m.get(2)).or(m.get(3)).map(|n| n.as_str().to_string())
}

const GROUP: &[&str] = &[
    "backlog", "todo", "todos", "tasks", "bugs", "issues", "fixes", "bugfixes", "features", "enhancements",
    "improvements", "chores", "docs", "documentation", "refactoring", "refactors", "cleanup", "cleanups", "debt",
    "ideas", "later", "soon", "now", "urgent", "critical", "misc", "miscellaneous", "ui", "ux", "api", "cli", "infra",
    "ci", "frontend", "backend", "mobile", "web", "tests", "testing", "performance", "security", "p0", "p1", "p2",
    "p3", "p4", "phase", "milestone", "sprint", "week", "priority", "tonight", "today", "tomorrow", "must", "should",
    "could", "nice", "features", "stories", "epics", "in-progress", "progress", "list", "items", "work", "crashes",
    "regressions", "requests",
];
const FILL: &[&str] = &[
    "open", "new", "known", "high", "low", "medium", "small", "big", "other", "my", "our", "the", "for", "of", "and",
    "to", "do", "this", "next", "in", "have", "haves", "a", "tech", "technical", "feature", "bug",
];
const DONE: &[&str] = &["done", "completed", "finished", "shipped", "already done"];
const INFO: &[&str] = &[
    "notes", "note", "context", "background", "intro", "introduction", "overview", "about", "rules", "ground rules",
    "constraints", "conventions", "guidelines", "instructions", "general", "general notes",
];
const DETAIL: &[&str] = &[
    "steps", "steps to reproduce", "how to reproduce", "repro", "reproduction", "expected", "expected behavior",
    "expected behaviour", "expected result", "actual", "actual behavior", "actual behaviour", "actual result",
    "acceptance", "acceptance criteria", "criteria", "definition of done", "why", "what", "how", "details",
    "description", "summary", "motivation", "problem", "solution", "proposal", "proposed solution", "requirements",
    "goal", "goals", "non-goals", "implementation", "approach", "scope", "out of scope", "impact", "references",
    "links", "open questions", "questions", "current behavior", "current behaviour", "todo", "example", "examples",
];

fn norm(title: &str) -> String {
    plain_words(title).trim_end_matches([':', '.', '?', '!']).trim().to_lowercase()
}

fn is_group(title: &str) -> bool {
    let t = norm(title);
    let words: Vec<&str> = t
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '&' | ',' | '(' | ')' | ':'))
        .filter(|w| !w.is_empty() && !w.chars().all(|c| c.is_ascii_digit()))
        .collect();
    words.iter().any(|w| GROUP.contains(w) || *w == "do") && words.iter().all(|w| GROUP.contains(w) || FILL.contains(w))
}

fn is(list: &[&str], title: &str) -> bool {
    list.contains(&norm(title).as_str())
}

fn markdown(text: &str) -> Vec<Entry> {
    let all = lines(text);
    let all = &all[front_matter(&all)..];
    let mut root = Section::default();
    let mut open: Vec<Section> = Vec::new();
    let mut i = 0;
    while i < all.len() {
        let l = all[i];
        let mut head = None;
        let mut used = 1;
        if !l.fenced {
            if let Some(m) = HEADING.captures(l.raw) {
                head = Some((m[1].len(), m.get(2).map_or("", |t| t.as_str())));
            } else if underlined(all, i) {
                head = Some((if all[i + 1].raw.starts_with('=') { 1 } else { 2 }, l.raw.trim()));
                used = 2;
            }
        }
        if let Some((level, title)) = head {
            while let Some(s) = open.pop_if(|s| s.level >= level) {
                open.last_mut().unwrap_or(&mut root).children.push(s);
            }
            for s in &mut open {
                s.all.extend(&all[i..i + used]);
            }
            open.push(Section { level, title, ..Section::default() });
        } else {
            for s in &mut open {
                s.all.push(l);
            }
            open.last_mut().unwrap_or(&mut root).body.push(l);
        }
        i += used;
    }
    while let Some(s) = open.pop() {
        open.last_mut().unwrap_or(&mut root).children.push(s);
    }
    let shape = Shape::of(&root);
    let mut out = Vec::new();
    group(&root, &Context::default(), &shape, &mut out);
    out
}

/// How many lines a `---` block of `key: value` lines at the top takes.
fn front_matter(all: &[Line]) -> usize {
    if all.first().is_none_or(|l| l.raw.trim_end() != "---") {
        return 0;
    }
    let Some(end) = all[1..].iter().position(|l| l.raw.trim_end() == "---") else { return 0 };
    let keys = all[1..=end].iter().all(|l| l.raw.starts_with([' ', '-']) || l.raw.contains(':'));
    if keys && end > 0 { end + 2 } else { 0 }
}

/// A heading written with a line of `===` or `---` under it.
fn underlined(all: &[Line], i: usize) -> bool {
    let l = all[i];
    let Some(under) = all.get(i + 1) else { return false };
    let u = under.raw.trim_end();
    !l.blank()
        && !under.fenced
        && columns(l.raw) == 0
        && marker(l.raw).is_none()
        && !l.rule()
        && (i == 0 || all[i - 1].blank())
        && u.len() >= 3
        && (u.replace('=', "").is_empty() || u.replace('-', "").is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// The heading is the item, all below it its text.
    Item,
    /// The heading names a group; the items are below it.
    Group,
    /// Said of all the items beside it.
    Info,
    /// Bullets under a heading: notes or items. The other headings of its level decide.
    Unsure,
}

/// What the headings of a document are, as far as one alone does not tell.
struct Shape {
    /// Titles found below several headings: parts of an item, such as `### Steps`.
    parts: Vec<String>,
    /// Levels at which a heading with bullets is an item.
    item_levels: Vec<usize>,
}

impl Shape {
    fn of(root: &Section) -> Shape {
        fn walk<'s, 'a>(s: &'s Section<'a>, out: &mut Vec<&'s Section<'a>>) {
            for c in &s.children {
                out.push(c);
                walk(c, out);
            }
        }
        let mut all = Vec::new();
        walk(root, &mut all);
        let mut under: BTreeMap<String, usize> = BTreeMap::new();
        for s in std::iter::once(&root).chain(&all) {
            let mut titles: Vec<String> = s.children.iter().map(|c| norm(c.title)).collect();
            titles.sort();
            titles.dedup();
            titles.into_iter().for_each(|t| *under.entry(t).or_default() += 1);
        }
        let parts = under.into_iter().filter(|(t, n)| *n > 1 && !is_group(t)).map(|(t, _)| t).collect();
        let mut shape = Shape { parts, item_levels: Vec::new() };
        let mut votes: BTreeMap<usize, (bool, usize, usize)> = BTreeMap::new();
        for s in all {
            let v = votes.entry(s.level).or_default();
            match shape.kind(s) {
                Kind::Item if !s.all.iter().all(Line::blank) => v.0 = true,
                Kind::Unsure => {
                    v.1 += 1;
                    let first = s.body.iter().find(|l| !l.blank());
                    v.2 += usize::from(first.is_some_and(|l| marker(l.raw).is_none()));
                }
                _ => {}
            }
        }
        shape.item_levels = votes
            .into_iter()
            .filter(|(_, (sure, unsure, told))| *sure || (*unsure > 1 && told * 2 > *unsure))
            .map(|(level, _)| level)
            .collect();
        shape
    }

    fn part(&self, title: &str) -> bool {
        is(DETAIL, title) || is(INFO, title) || self.parts.contains(&norm(title))
    }

    fn kind(&self, s: &Section) -> Kind {
        if BOX.is_match(s.title) {
            return Kind::Item;
        }
        if is(INFO, s.title) {
            return Kind::Info;
        }
        if is_group(s.title) || is(DONE, s.title) {
            return Kind::Group;
        }
        let number = heading_number(s.title);
        if let Some(n) = &number
            && is_group(s.title.trim_start_matches(n.as_str()).trim_start_matches(['.', ')', ':']))
        {
            return Kind::Group;
        }
        if !s.children.is_empty() {
            let numbered = number.is_some() && s.children.iter().all(|c| heading_number(c.title).is_none());
            let parts = s.children.iter().all(|c| self.part(c.title));
            return if numbered || parts { Kind::Item } else { Kind::Group };
        }
        let marks: Vec<Marker> = s.body.iter().filter(|l| !l.fenced).filter_map(|l| marker(l.raw)).collect();
        if number.is_some() || marks.is_empty() {
            return Kind::Item;
        }
        let first = s.body.iter().find(|l| !l.blank()).and_then(|l| marker(l.raw));
        if first.is_some_and(|m| m.ticked.is_some()) { Kind::Group } else { Kind::Unsure }
    }
}

fn group(s: &Section, context: &Context, shape: &Shape, out: &mut Vec<Entry>) {
    let mut context = context.clone();
    let intro = body(&s.body, &context, s.children.is_empty(), out);
    if !intro.is_empty() && !s.children.is_empty() {
        context.prose.push(intro);
    }
    let kind = |c: &Section| match shape.kind(c) {
        Kind::Unsure if shape.item_levels.contains(&c.level) => Kind::Item,
        Kind::Unsure => Kind::Group,
        k => k,
    };
    let only_info = s.body.iter().all(Line::blank) && s.children.iter().all(|c| kind(c) == Kind::Info);
    let mut said = Vec::new();
    let from = out.len();
    for c in &s.children {
        let name = plain_words(c.title);
        match kind(c) {
            Kind::Info if !only_info => said.push(format!("{name}:\n{}", join(&c.all, 0))),
            Kind::Item => {
                let tick = BOX.captures(c.title);
                let title = BOX.replace(c.title, "");
                out.push(Entry {
                    label: heading_number(c.title),
                    done: context.done || tick.is_some_and(|t| &t[1] != " "),
                    text: format!("{title}\n{}", join(&c.all, 0)).trim_end().to_string(),
                    context: context.clone(),
                    ..Entry::default()
                });
            }
            _ => {
                let mut inner = context.clone();
                inner.names.push(name.trim_end_matches(':').to_string());
                inner.done |= is(DONE, c.title);
                group(c, &inner, shape, out);
            }
        }
    }
    // A section of rules is said of every entry of its group, those before it too.
    for e in if said.is_empty() { &mut [] } else { &mut out[from..] } {
        e.context.prose.extend(said.iter().cloned());
    }
}

/// The entries of text without headings. Returns the prose before the first one.
fn body(lines: &[Line], context: &Context, last: bool, out: &mut Vec<Entry>) -> String {
    let tops = tops(lines);
    if tops.is_empty() {
        if !last {
            return join(lines, 0);
        }
        plain(lines, context, out);
        return String::new();
    }
    let first = tops[0].0;
    let mut labels: Vec<usize> = (0..lines.len())
        .filter(|&i| names_group(lines, i) && tops.iter().any(|t| t.0 == next_text(lines, i)))
        .collect();
    if labels.is_empty()
        && let Some(starts) = led_by_prose(lines, &tops)
    {
        for (n, &at) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(lines.len());
            out.push(Entry {
                done: context.done,
                text: join(&lines[at..end], 0),
                context: context.clone(),
                ..Entry::default()
            });
        }
        return String::new();
    }
    labels.sort_unstable();
    let intro = join(&lines[..first.min(labels.first().copied().unwrap_or(first))], 0);
    let mut base = context.clone();
    if !intro.is_empty() {
        base.prose.push(intro.clone());
    }
    let same = tops.len() > 1 && tops.iter().all(|t| t.1.number.is_some() && t.1.number == tops[0].1.number);
    let mut here = base.clone();
    for (n, (at, m)) in tops.iter().enumerate() {
        if let Some(l) = labels.iter().rev().find(|l| *l < at) {
            let name = plain_words(lines[*l].raw).trim_end_matches(':').to_string();
            here = base.clone();
            here.done |= is(DONE, &name);
            here.names.push(name);
        }
        let end = tops.get(n + 1).map_or(lines.len(), |t| t.0);
        let end = labels.iter().copied().find(|l| l > at && *l < end).unwrap_or(end);
        let rest = &lines[at + 1..end];
        let below = rest.iter().filter(|l| !l.blank()).map(|l| columns(l.raw)).filter(|c| *c > m.indent).min();
        let width = below.unwrap_or(m.content);
        let head = &lines[*at].raw[m.text..];
        let done = here.done || m.ticked == Some(true);
        if m.ticked == Some(true) && !here.done {
            // A box still open below a ticked one is work left to do.
            let mut inner = here.clone();
            inner.names.push(title(head));
            let mut open = Vec::new();
            let dented: Vec<Line> = rest.iter().map(|l| Line { raw: dedent(l.raw, width), ..*l }).collect();
            if dented.iter().any(|l| !l.fenced && marker(l.raw).is_some_and(|m| m.ticked == Some(false))) {
                body(&dented, &inner, true, &mut open);
            }
            let boxes: Vec<String> = dented
                .iter()
                .filter(|l| !l.fenced)
                .filter_map(|l| marker(l.raw).filter(|m| m.ticked == Some(false)).map(|m| l.raw[m.text..].to_string()))
                .collect();
            open.retain(|e| !e.done && boxes.iter().any(|b| e.text.starts_with(b.as_str())));
            open.iter_mut().for_each(|e| {
                e.label = None;
                e.inner = true;
            });
            out.push(Entry {
                label: m.number.clone().filter(|_| !same),
                done,
                text: head.into(),
                context: here.clone(),
                ..Entry::default()
            });
            out.append(&mut open);
            continue;
        }
        let text = format!("{head}\n{}", join(rest, width));
        out.push(Entry {
            label: m.number.clone().filter(|_| !same),
            done,
            text: text.trim().to_string(),
            context: here.clone(),
            ..Entry::default()
        });
    }
    intro
}

/// The markers that start an entry, not those of notes inside one.
fn tops(lines: &[Line]) -> Vec<(usize, Marker)> {
    let number = |m: &Marker| m.number.as_ref().and_then(|n| n.parse::<u64>().ok());
    let mut out: Vec<(usize, Marker)> = Vec::new();
    // Below `Steps:` and the like, bullets up to the next blank line are notes.
    let mut noted = false;
    for (i, l) in lines.iter().enumerate() {
        let inside = i > 0 && l.fenced && lines[i - 1].fenced;
        if l.blank() {
            noted = noted && next_text(lines, i) == i + 1 && lines[i - 1].raw.trim_end().ends_with(':');
            continue;
        }
        let found = if inside || l.rule() { None } else { marker(l.raw) };
        match found {
            Some(m) if out.last().is_none_or(|(_, top)| m.indent < top.indent + 2) => {
                let goes_on = |(_, top): &(usize, Marker)| number(&m).is_some_and(|n| number(top) == n.checked_sub(1));
                noted = noted && !out.last().is_some_and(goes_on);
                if !noted {
                    out.push((i, m));
                }
            }
            Some(_) => {}
            None => {
                if !out.is_empty() && !l.fenced {
                    noted = columns(l.raw) == 0 && l.raw.trim_end().ends_with(':') && is(DETAIL, l.raw);
                }
            }
        }
    }
    // 1. title / - note / 2. title: the numbers go on, so the bullets between are notes.
    let mut last = None;
    let mut between = false;
    let mut notes = false;
    for (_, m) in &out {
        match number(m) {
            Some(n) => {
                notes |= between && last.is_some_and(|l| n == l + 1);
                last = Some(n);
                between = false;
            }
            None => between = last.is_some(),
        }
    }
    if notes && out.first().is_some_and(|(_, m)| m.number.is_some()) {
        out.retain(|(_, m)| m.number.is_some());
    }
    out
}

fn next_text(lines: &[Line], i: usize) -> usize {
    (i + 1..lines.len()).find(|&j| !lines[j].blank()).unwrap_or(lines.len())
}

/// `Bugs:`, `**Bugs**` or `Bugs` on a line of its own over a list.
fn names_group(lines: &[Line], i: usize) -> bool {
    let l = lines[i];
    if l.blank() || l.fenced || columns(l.raw) > 0 || marker(l.raw).is_some() || is(DETAIL, l.raw) {
        return false;
    }
    // The last line of a paragraph is not a name.
    if i > 0 && !lines[i - 1].blank() && marker(lines[i - 1].raw).is_none() && columns(lines[i - 1].raw) == 0 {
        return false;
    }
    let t = l.raw.trim();
    let bold = t.len() > 4 && t.starts_with("**") && t.ends_with("**") && t.matches("**").count() == 2;
    t.chars().count() <= 60 && (t.ends_with(':') || t.ends_with(":**") || bold || is_group(t) || is(DONE, t))
}

/// Lines each with their own bullets right below: the lines are the entries. Where each starts.
fn led_by_prose(lines: &[Line], tops: &[(usize, Marker)]) -> Option<Vec<usize>> {
    if tops.iter().any(|(_, m)| m.ticked.is_some() || m.number.is_some()) {
        return None;
    }
    let mut starts = Vec::new();
    let mut led = false;
    for (i, l) in lines.iter().enumerate() {
        let after_gap = i == 0 || lines[i - 1].blank();
        if after_gap && !l.blank() {
            led = false;
            if tops.iter().any(|t| t.0 == i) || l.fenced || columns(l.raw) > 0 {
                return None;
            }
            starts.push(i);
        }
        led |= tops.iter().any(|t| t.0 == i);
        if (i + 1 == lines.len() || lines[i + 1].blank()) && !l.blank() && !led {
            return None;
        }
    }
    (starts.len() > 1).then_some(starts)
}

static HASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#(\d+)[:.)]?\s+").expect("a valid pattern"));

/// Text with no list and no headings: a line each, or a paragraph each.
fn plain(lines: &[Line], context: &Context, out: &mut Vec<Entry>) {
    let mut here = context.clone();
    // Lines that go on from the one above are one with it.
    let mut parts: Vec<(usize, usize, bool)> = Vec::new();
    let mut gap = true;
    let mut ruled = false;
    for (i, l) in lines.iter().enumerate() {
        if l.blank() || l.rule() {
            ruled |= l.rule();
            gap = true;
            continue;
        }
        let goes_on = l.fenced || columns(l.raw) > 0 || (!gap && wrapped(lines[i - 1].raw, l.raw));
        match parts.last_mut() {
            Some(p) if goes_on => p.1 = i + 1,
            _ => parts.push((i, i + 1, gap)),
        }
        gap = false;
    }
    let blocks = parts.iter().filter(|p| p.2).count();
    let by_rule = ruled
        && blocks > 1
        && lines.split(Line::rule).any(|c| {
            let t = join(c, 0);
            t.contains("\n\n")
        });
    let by_block = blocks > 1 && blocks < parts.len();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (n, &(from, to, starts)) in parts.iter().enumerate() {
        let fresh = if by_rule {
            n == 0 || lines[parts[n - 1].1..from].iter().any(Line::rule)
        } else {
            starts || !by_block
        };
        match spans.last_mut() {
            Some(s) if !fresh => s.1 = to,
            _ => spans.push((from, to)),
        }
    }
    let many = spans.len() > 1;
    for (n, &(from, to)) in spans.iter().enumerate() {
        let text = join(&lines[from..to], 0);
        // "Tonight, please:" leads the entries below it.
        if many && n + 1 < spans.len() && text.ends_with(':') && (n == 0 || !text.contains('\n')) {
            let name = plain_words(&text).trim_end_matches(':').to_string();
            here = context.clone();
            here.done |= is(DONE, &name);
            here.names.push(name);
            continue;
        }
        let label = HASH.captures(&text).map(|m| m[1].to_string());
        out.push(Entry { label, done: here.done, text, context: here.clone(), ..Entry::default() });
    }
}

/// `line` is the rest of a paragraph wrapped by an editor: the line above was full, so this one's
/// first word did not fit there, and it starts in the middle of a sentence.
fn wrapped(above: &str, line: &str) -> bool {
    let word = line.split_whitespace().next().unwrap_or_default().chars().count();
    let above = above.trim_end();
    above.chars().count() + word + 1 > 72
        && !above.ends_with(['.', '!', '?', ':'])
        && line.starts_with(|c: char| c.is_lowercase())
}

// ---- JSON and tables

const LISTS: &[&str] = &["items", "tasks", "issues", "backlog", "todos", "todo", "entries"];

fn json(text: &str) -> Result<Option<Vec<Entry>>> {
    let t = text.trim();
    if !t.starts_with(['{', '[']) {
        return Ok(None);
    }
    let bad = |why: String| -> NightError { other(format!("the backlog looks like JSON but does not read: {why}")) };
    let value: Value = match serde_json::from_str(t) {
        Ok(v) => v,
        Err(e) => {
            // One object on each line, as exports have it.
            let rows: Vec<Value> = t
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map_while(|l| serde_json::from_str(l).ok().filter(Value::is_object))
                .collect();
            if rows.len() > 1 && rows.len() == t.lines().filter(|l| !l.trim().is_empty()).count() {
                Value::Array(rows)
            } else if t.starts_with('{') || t[1..].trim_start().starts_with(['"', '{']) {
                return Err(bad(e.to_string()));
            } else {
                return Ok(None); // `[ ] a box` or `[area] a line`
            }
        }
    };
    let rows = match value {
        Value::Array(rows) => rows,
        Value::Object(map) => match LISTS.iter().find_map(|k| map.get(*k)) {
            Some(Value::Array(rows)) => rows.clone(),
            Some(_) => return Err(bad("its list is not an array".into())),
            None => vec![Value::Object(map)],
        },
        _ => return Err(bad("expected an array of entries".into())),
    };
    let mut out = Vec::new();
    for (n, row) in rows.into_iter().enumerate() {
        match row {
            Value::String(text) => out.push(Entry { text, ..Entry::default() }),
            Value::Object(map) => out.push(fields(map.into_iter().collect(), &format!("entry {}", n + 1))?),
            _ => return Err(bad(format!("entry {} is neither text nor an object", n + 1))),
        }
    }
    Ok(Some(out))
}

const TITLE: &[&str] = &["title", "summary", "name", "task", "item", "subject"];
const TEXT: &[&str] = &["text", "body", "description", "details", "content", "notes"];
const LABEL: &[&str] = &["id", "number", "key", "issue key", "no", "nr", "#"];
const AFTER_KEY: &[&str] = &["after", "depends on", "depends_on", "dependson", "blocked by", "blocked_by", "blockedby"];
const STATUS: &[&str] = &["done", "completed", "checked", "closed", "ticked", "state", "status"];

/// An entry from named fields. A field with no meaning here goes into the text: it may matter to
/// whoever does the work.
fn fields(fields: Vec<(String, Value)>, who: &str) -> Result<Entry> {
    let mut e = Entry::default();
    let (mut title, mut texts, mut more) = (Vec::new(), Vec::new(), Vec::new());
    for (key, value) in fields {
        let k = key.trim().to_lowercase();
        let said = match &value {
            Value::Null => continue,
            Value::String(s) if s.trim().is_empty() => continue,
            Value::String(s) => s.trim_end().to_string(),
            v => v.to_string(),
        };
        if AFTER_KEY.contains(&k.as_str()) {
            let list = match value {
                Value::Array(l) => l,
                v => vec![v],
            };
            for v in list {
                match v {
                    Value::Number(n) => e.after.push(n.to_string()),
                    Value::String(s) => {
                        e.after.extend(s.split([',', ';']).flat_map(str::split_whitespace).map(|w| {
                            let w = w.trim_start_matches('#');
                            w.to_string()
                        }));
                    }
                    _ => return Err(other(format!("{who}: \"{key}\" must hold numbers of other entries"))),
                }
            }
        } else if LABEL.contains(&k.as_str()) && e.label.is_none() {
            e.label = Some(said.trim().trim_start_matches('#').to_string());
        } else if STATUS.contains(&k.as_str()) {
            let s = said.trim().to_lowercase();
            if value == Value::Bool(true)
                || ["done", "closed", "completed", "complete", "resolved", "true", "yes", "x", "shipped", "merged"]
                    .contains(&s.as_str())
            {
                e.done = true;
            } else if value != Value::Bool(false) {
                more.push(format!("{key}: {said}"));
            }
        } else if TITLE.contains(&k.as_str()) {
            title.push(said);
        } else if TEXT.contains(&k.as_str()) {
            texts.push(said);
        } else {
            more.push(format!("{key}: {said}"));
        }
    }
    title.append(&mut texts);
    if title.is_empty() {
        return Err(other(format!("{who} has no title or text")));
    }
    e.text = title.join("\n\n");
    if !more.is_empty() {
        e.text = format!("{}\n\n{}", e.text, more.join("\n"));
    }
    Ok(e)
}

/// CSV and the like, when the first line is a header that names a title.
fn table(text: &str) -> Result<Option<Vec<Entry>>> {
    let Some(first) = text.lines().find(|l| !l.trim().is_empty()) else { return Ok(None) };
    let piped = first.trim_start().starts_with('|');
    let rows: Vec<Vec<String>> = if piped {
        text.lines().take_while(|l| l.trim().is_empty() || l.trim_start().starts_with('|')).map(pipe_row).collect()
    } else {
        let Some(by) = ['\t', ';', ','].into_iter().find(|c| first.contains(*c)) else { return Ok(None) };
        csv(text, by)
    };
    let mut rows = rows.into_iter().filter(|r| r.iter().any(|c| !c.trim().is_empty()));
    let head: Vec<String> = rows.next().unwrap_or_default().into_iter().map(|c| c.trim().to_string()).collect();
    let known = |list: &[&str], c: &String| list.contains(&c.to_lowercase().as_str());
    let titled = head.iter().any(|c| known(TITLE, c));
    let others = head.iter().filter(|c| [TEXT, LABEL, AFTER_KEY, STATUS].iter().any(|l| known(l, c))).count();
    // "Title, summary and name" may be a line of plain text; a header has a second known column,
    // or no spaces.
    let plain = others == 0 && head.iter().any(|c| c.contains(' ') || c.is_empty());
    if head.len() < 2 || !titled || (plain && !piped) {
        return Ok(None);
    }
    if piped {
        let rest: Vec<&str> =
            text.lines().skip_while(|l| l.trim().is_empty() || l.trim_start().starts_with('|')).collect();
        if rest.iter().any(|l| !l.trim().is_empty()) {
            return Ok(None); // a table inside a larger text
        }
    }
    let mut out = Vec::new();
    for (n, row) in rows.enumerate() {
        if piped && row.iter().all(|c| !c.trim().is_empty() && c.trim().trim_matches([':', '-']).is_empty()) {
            continue; // |---|---|
        }
        if row.len() > head.len() {
            return Err(other(format!(
                "row {} of the table has {} cells, its header {}: put quotes around text that holds the separator",
                n + 1,
                row.len(),
                head.len()
            )));
        }
        let row = head.iter().cloned().zip(row.into_iter().map(Value::String)).collect();
        out.push(fields(row, &format!("row {}", n + 1))?);
    }
    Ok(Some(out))
}

fn pipe_row(line: &str) -> Vec<String> {
    let t = line.trim().trim_start_matches('|');
    let t = t.strip_suffix('|').unwrap_or(t);
    t.replace("\\|", "\u{1}").split('|').map(|c| c.trim().replace('\u{1}', "|")).collect()
}

fn csv(text: &str, by: char) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut cell) = (Vec::new(), Vec::new(), String::new());
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' if quoted => quoted = false,
            '"' if cell.trim().is_empty() => {
                cell.clear();
                quoted = true;
            }
            c if quoted => cell.push(c),
            c if c == by => row.push(std::mem::take(&mut cell)),
            '\n' => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            c => cell.push(c),
        }
    }
    row.push(cell);
    rows.push(row);
    rows
}
