//! The report as Markdown, and a running night on a terminal.

use super::*;

/// The report as Markdown. Text of items, agents and tests cannot add markup of its own.
pub fn markdown(m: &Morning) -> String {
    let mut o = format!("# Night {}\n\n**{}**\n", words(&m.id), words(&m.lead));
    for f in &m.first {
        o.push_str(&format!("\n> **{}**\n", words(f)));
    }
    if !m.needs_owner.is_empty() {
        o.push_str("\n## What needs you\n\n");
        m.needs_owner.iter().for_each(|n| o.push_str(&format!("- {}\n", words(n))));
    }
    if let Some(a) = &m.accept {
        o.push_str(&format!("\nNothing is on {} yet. To move it to the final commit: {}\n", code(&m.target), code(a)));
    }

    o.push_str(&format!("\n## Shipped ({} of {})\n", m.shipped.len(), m.total));
    if m.shipped.is_empty() {
        o.push_str("\nNothing.\n");
    }
    for s in &m.shipped {
        o.push_str(&format!("\n### {}. {}\n\n", s.work.id, words(&s.work.title)));
        s.gaps.iter().for_each(|g| o.push_str(&format!("- **{}**\n", words(g))));
        if let Some(show) = &s.show {
            o.push_str(&format!("- The change: {}\n", code(show)));
        }
        o.push_str(&format!("- The suite on it: {}\n", words(&s.suite_says)));
        probes(&mut o, &s.probes);
        history(&mut o, &s.work);
    }

    if !m.set_aside.is_empty() {
        o.push_str(&format!("\n## Set aside ({})\n", m.set_aside.len()));
    }
    for a in &m.set_aside {
        o.push_str(&format!("\n### {}. {}\n\n", a.work.id, words(&a.work.title)));
        o.push_str(&format!("- Why: {}\n", quote(&a.why)));
        if let Some(show) = &a.show {
            o.push_str(&format!("- The change: {}\n", code(show)));
        } else if let Some(c) = &a.work.commit {
            o.push_str(&format!("- Last handed in: {}\n", code(c)));
        }
        probes(&mut o, &a.probes);
        history(&mut o, &a.work);
    }
    if !m.unfinished.is_empty() {
        o.push_str(&format!("\n## Not ended ({})\n\n", m.unfinished.len()));
        for u in &m.unfinished {
            o.push_str(&format!("- {}. {}: {}\n", u.work.id, words(&u.work.title), words(&u.stage)));
        }
    }

    o.push_str("\n## The suite\n\n");
    if !m.suite.is_empty() {
        o.push_str(&format!("- Command: {}\n", code(&m.suite)));
    }
    for (name, run) in [("Before the night", &m.suite_before), ("On the final commit", &m.suite_after)] {
        let says = run.as_ref().map_or_else(|| "not run".into(), |r| suite_says(r, m.counts_tests));
        o.push_str(&format!("- {name}: {}\n", words(&says)));
        let Some(r) = run else { continue };
        names(&mut o, "Failed", &r.failed);
        names(&mut o, "Failing since before the night", &r.known);
        if !r.green && !r.tail.trim().is_empty() {
            o.push_str(&format!("\n{}\n", fenced(&r.tail)));
        }
    }
    names(&mut o, "Flaky: failed, then passed unchanged", &m.flaky);
    if let Some(c) = by_hand(m) {
        o.push_str(&format!("\nTo test the final commit yourself:\n\n{}\n", fenced(&c)));
    }

    remarks(&mut o, "Edits to existing tests that the checker accepted", &m.accepted_edits);
    remarks(&mut o, "What the checker claimed and the engine did not see when it ran it", &m.claims_not_held);
    o.push_str("\n## Time and money\n\n| | |\n|---|---|\n");
    facts(m).into_iter().for_each(|(k, v)| o.push_str(&format!("| {k} | {} |\n", words(&v))));
    if !m.notes.is_empty() {
        o.push_str("\n## Notes of the night\n\n");
        m.notes.iter().for_each(|n| o.push_str(&format!("- {}\n", quote(n))));
    }
    o
}

fn probes(o: &mut String, list: &[Proof]) {
    for p in list {
        o.push_str(&format!("- Probe {}: {} ({})\n", code(&p.name), words(&p.claim), words(&p.says)));
    }
}

fn history(o: &mut String, w: &Work) {
    w.notes.iter().for_each(|n| o.push_str(&format!("- The check notes: {}\n", quote(n))));
    if !w.sent_back.is_empty() {
        o.push_str(&format!(
            "- Sent back {}, {} used:\n",
            many(w.sent_back.len(), "time", "times"),
            many(w.attempts as usize, "try", "tries")
        ));
        w.sent_back.iter().for_each(|s| o.push_str(&format!("  - {}: {}\n", words(&s.stage), quote(&s.why))));
    }
}

fn names(o: &mut String, what: &str, list: &[String]) {
    if !list.is_empty() {
        o.push_str(&format!("- {what} ({}): {}\n", list.len(), list.iter().map(|n| code(n)).collect::<Vec<_>>().join(", ")));
    }
}

fn remarks(o: &mut String, what: &str, list: &[Remark]) {
    if !list.is_empty() {
        o.push_str(&format!("\n## {what} ({})\n\n", list.len()));
        list.iter().for_each(|r| o.push_str(&format!("- Item {}: {}\n", r.item, quote(&r.text))));
    }
}

/// Words with every sign that Markdown or HTML would read escaped, on one line.
fn words(s: &str) -> String {
    let mut out = String::new();
    let line = one_line(s);
    for (i, c) in line.char_indices() {
        let inside = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let plain = c == '_' && inside(line[..i].chars().last()) && inside(line[i + 1..].chars().next());
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '~' | '&' | '!' | '#') && !plain {
            out.push('\\');
        }
        out.push(c);
    }
    // A URL would become a link by itself, and `@name` a mention.
    out.replace("://", ":\u{200b}//").replace('@', "@\u{200b}")
}

/// Text that may have lines: one line as words, more as a block below its bullet.
fn quote(s: &str) -> String {
    let s = clean(s);
    let s = s.trim();
    match s.split_once('\n') {
        None => words(s),
        Some((head, _)) if head.chars().count() < 200 && s.lines().count() < 2 => words(head),
        Some(_) => format!("\n\n{}\n", fenced(s).lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")),
    }
}

/// A code span no backtick inside can end.
fn code(s: &str) -> String {
    let s = one_line(s);
    let ticks = "`".repeat(longest(&s) + 1);
    if s.contains('`') { format!("{ticks} {s} {ticks}") } else { format!("{ticks}{s}{ticks}") }
}

fn fenced(s: &str) -> String {
    let s = clean(s);
    let ticks = "`".repeat((longest(&s) + 1).max(3));
    format!("{ticks}\n{}\n{ticks}", s.trim_end())
}

fn longest(s: &str) -> usize {
    s.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// Lines of items a terminal gets at most.
const ROWS: usize = 24;

/// A running night at a glance, for `fleetos night status`.
pub fn progress(state: &State, now_ms: i64) -> String {
    let Some(plan) = &state.plan else { return "This night has no plan yet.\n".into() };
    let m = morning(state);
    let mut o = format!("Night {}: {}\n", one_line(&m.id), one_line(&m.lead));
    for f in m.first.iter().filter(|_| state.closed.is_some()) {
        o.push_str(&format!("! {}\n", one_line(f)));
    }
    let count = counts(state);
    let order = ["landed", "ready", "checking", "working", "waiting", "set aside"];
    let line: Vec<String> = order.iter().map(|k| format!("{} {k}", count.get(k).unwrap_or(&0))).collect();
    o.push_str(&format!("  {}\n", line.join("   ")));
    let took = ago(state.closed_at.unwrap_or(now_ms) - state.opened_at);
    let spent = spent(&m.spend);
    let cap = plan.settings.max_cost_usd.map(|c| format!(" of at most ${c:.2}")).unwrap_or_default();
    let tip = if same(&m.tip, &m.base) { "nothing landed yet".into() } else { format!("tip {}", short(&m.tip)) };
    o.push_str(&format!("  {took} {}, spent {spent}{cap}, {tip}\n", if state.closed.is_some() { "in all" } else { "in" }));
    if state.baseline.is_none() && state.closed.is_none() {
        o.push_str("  The suite has not yet run on the starting commit.\n");
    }
    if let Some(until) = state.paused_until {
        o.push_str(&format!("  Paused until {} (in {}).\n", when(until * 1000), ago(until * 1000 - now_ms)));
    }

    let title = |id: u32| {
        let t = plan.items.iter().find(|i| i.id == id).map(|i| one_line(&i.title)).unwrap_or_default();
        if t.chars().count() > 60 { format!("{}...", t.chars().take(57).collect::<String>().trim_end()) } else { t }
    };
    let mut rows: Vec<String> = Vec::new();
    for want in [Stage::Ready, Stage::Checking, Stage::Working] {
        for (id, i) in state.items.iter().filter(|(_, i)| i.stage == want) {
            let doing = match (&i.stage, &i.turn) {
                (Stage::Ready, _) => "ready",
                (_, Some((r, _, _))) => role(*r),
                (Stage::Checking, None) => "to check",
                _ => "between turns",
            };
            let since = i.started_at.map(|s| ago(now_ms - s)).unwrap_or_default();
            let back = if i.sent_back.is_empty() { String::new() } else { format!("  [sent back {}x]", i.sent_back.len()) };
            rows.push(format!("  {id:>4}  {doing:<13} {since:>7}  {}{back}\n", title(*id)));
        }
    }
    if !rows.is_empty() && state.closed.is_none() {
        o.push('\n');
        let more = rows.len().saturating_sub(ROWS);
        rows.iter().take(ROWS).for_each(|r| o.push_str(r));
        if more > 0 {
            o.push_str(&format!("        and {more} more\n"));
        }
    }
    if !m.set_aside.is_empty() {
        o.push_str("\nSet aside:\n");
        for a in m.set_aside.iter().take(10) {
            let why: String = one_line(&a.why).chars().take(100).collect();
            o.push_str(&format!("  {:>4}  {}: {why}\n", a.work.id, title(a.work.id)));
        }
        if m.set_aside.len() > 10 {
            o.push_str(&format!("        and {} more\n", m.set_aside.len() - 10));
        }
    }
    if let Some(n) = state.notes.last() {
        o.push_str(&format!("\nLast note: {}\n", one_line(n)));
    }
    if let Some(a) = &m.accept {
        o.push_str(&format!("\nTo take it: {}\n", one_line(a)));
    }
    o
}

fn ago(ms: i64) -> String {
    let min = ms.max(0) / 60_000;
    if min >= 60 { format!("{}h{:02}m", min / 60, min % 60) } else { format!("{min}m") }
}
