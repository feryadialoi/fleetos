//! What the owner reads in the morning (specs/night-shift.md R-015).
//!
//! It says what the journal shows and no more: what is not proven is called that, and numbers are
//! only ever rounded to the worse side.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::{Aside, Item, ItemState, ProbeRun, Role, Stage, State, SuiteFormat, SuiteRun, Usage};

mod html;
mod text;

pub use html::html;
pub use text::{markdown, progress};

/// How a note in [`crate::Event::Checked`] begins when the checker claimed a failure that the
/// engine did not see when it ran the probe (R-008).
pub const DID_NOT_HOLD: &str = "did not hold: ";

/// A night, ready to be shown.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Morning {
    pub id: String,
    /// One sentence: how much shipped, whether the final tip is green, whether the owner is needed.
    pub lead: String,
    /// What must be read before the rest: the night is not over, or its end was not checked.
    pub first: Vec<String>,
    /// All items ended and the last check ran.
    pub finished: bool,
    /// `None`: the suite has not run on the final tip.
    pub green: Option<bool>,
    pub needs_owner: Vec<String>,
    /// The command that moves the owner's branch; `None` while there is nothing sound to accept.
    pub accept: Option<String>,
    pub repo: String,
    pub target: String,
    pub branch: String,
    pub base: String,
    pub tip: String,
    /// The full test command.
    pub suite: String,
    pub total: usize,
    /// Every item is in exactly one of these three.
    pub shipped: Vec<Shipped>,
    pub set_aside: Vec<SetAside>,
    pub unfinished: Vec<Unfinished>,
    pub suite_before: Option<SuiteRun>,
    pub suite_after: Option<SuiteRun>,
    /// Whether the suite tells its tests apart, or only whether all passed.
    pub counts_tests: bool,
    pub flaky: Vec<String>,
    pub spend: Spend,
    pub time: Time,
    pub claims_not_held: Vec<Remark>,
    /// Edits to existing tests that the checker accepted, by name.
    pub accepted_edits: Vec<Remark>,
    pub notes: Vec<String>,
    pub restarts: u32,
}

/// What every item has, wherever it ended.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Work {
    pub id: u32,
    pub title: String,
    pub text: String,
    pub after: Vec<u32>,
    /// Tries that were used up.
    pub attempts: u32,
    pub sent_back: Vec<SentBack>,
    /// Notes of the check that are not in [`Morning::claims_not_held`].
    pub notes: Vec<String>,
    /// The commit its worker last handed in.
    pub commit: Option<String>,
    pub usage: Usage,
    /// From its start to its end, waiting included.
    pub seconds: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SentBack {
    pub stage: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Remark {
    pub item: u32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Shipped {
    #[serde(flatten)]
    pub work: Work,
    pub merge: Option<String>,
    /// The suite on the merge.
    pub run: Option<SuiteRun>,
    pub suite_says: String,
    pub probes: Vec<Proof>,
    /// Whether a probe failed without the change and passes with it.
    pub shown: bool,
    /// What the proof lacks, in plain words.
    pub gaps: Vec<String>,
    /// To run again by hand.
    pub show: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Proof {
    pub name: String,
    pub claim: String,
    pub before: Option<bool>,
    pub after: bool,
    /// On the final tip. `None`: not run there.
    pub at_end: Option<bool>,
    pub says: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetAside {
    #[serde(flatten)]
    pub work: Work,
    /// `attempts`, `refused`, `blocked`, `bounds`, `unchecked`, `taken_out`, or `broken`: it is on the line, but
    /// its probe fails at the end.
    pub kind: &'static str,
    pub why: String,
    pub probes: Vec<Proof>,
    pub show: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unfinished {
    #[serde(flatten)]
    pub work: Work,
    /// Where it is.
    pub stage: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Spend {
    pub usage: Usage,
    /// Some items used tokens and their agents gave no price: the sum is a lower bound.
    pub unpriced_items: usize,
    pub per_landed_usd: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Time {
    /// Unix milliseconds.
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    pub hours: Option<f64>,
    pub hours_per_landed: Option<f64>,
}

/// The report of a night, finished or not.
pub fn morning(state: &State) -> Morning {
    let Some(plan) = &state.plan else {
        let lead = "This night was never opened: its journal has no plan.".to_string();
        return Morning { first: vec![lead.clone()], lead, ..Morning::default() };
    };
    let mut m = Morning {
        id: plan.id.clone(),
        repo: plan.repo.display().to_string(),
        target: plan.target.clone(),
        branch: format!("night/{}", plan.id),
        base: plan.base.clone(),
        tip: state.tip.clone(),
        suite: plan.settings.suite.clone(),
        total: plan.items.len(),
        suite_before: state.baseline.clone(),
        suite_after: state.closed.as_ref().map(|c| c.0.clone()),
        counts_tests: plan.settings.format == SuiteFormat::Cargo,
        notes: state.notes.clone(),
        restarts: state.restarts,
        ..Morning::default()
    };
    // A run on another commit says nothing of the tip.
    m.green = state.closed.as_ref().filter(|c| same(&c.0.commit, &m.tip)).map(|c| c.0.green);

    for item in &plan.items {
        let at = state.items.get(&item.id).cloned().unwrap_or_default();
        let work = work(item, &at);
        for n in &at.notes {
            if let Some(claim) = n.strip_prefix(DID_NOT_HOLD) {
                m.claims_not_held.push(Remark { item: item.id, text: claim.to_string() });
            }
        }
        m.accepted_edits.extend(at.accepted.iter().map(|a| Remark { item: item.id, text: a.clone() }));
        match &at.stage {
            Stage::Landed => {
                let probes = proofs(state, item.id, &at);
                let lost: Vec<&str> =
                    probes.iter().filter(|p| p.at_end == Some(false)).map(|p| p.name.as_str()).collect();
                if lost.is_empty() {
                    m.shipped.push(shipped(work, &at, probes, state.closed.is_some(), m.counts_tests));
                } else {
                    let why = format!(
                        "It landed, but on the final commit its probe fails: {}. Its change is still on the line.",
                        lost.join(", ")
                    );
                    let show = at.merge.as_deref().map(show);
                    m.set_aside.push(SetAside { work, kind: "broken", why, probes, show });
                }
            }
            Stage::Aside(why) => {
                let (kind, why) = aside(why, &plan.items, at.attempt);
                let show = at.merge.as_deref().map(show);
                let probes = proofs(state, item.id, &at);
                m.set_aside.push(SetAside { work, kind, why, probes, show });
            }
            _ => {
                let stage = stage(state, item, &at);
                m.unfinished.push(Unfinished { work, stage });
            }
        }
    }
    m.finished = state.closed.is_some() && m.unfinished.is_empty();
    m.flaky.clone_from(&state.flaky);
    let runs = state.baseline.iter().chain(state.items.values().filter_map(|i| i.run.as_ref()));
    for f in runs.flat_map(|r| &r.flaky) {
        if !m.flaky.contains(f) {
            m.flaky.push(f.clone());
        }
    }

    // What no longer works at the end is not counted: it would make each change look cheaper.
    let landed = m.shipped.len();
    m.spend = Spend {
        usage: state.spent,
        unpriced_items: state
            .items
            .values()
            .filter(|i| i.usage.cost_usd.is_none() && i.usage.input_tokens + i.usage.output_tokens > 0)
            .count(),
        per_landed_usd: state.spent.cost_usd.filter(|_| landed > 0).map(|c| c / landed as f64),
    };
    let hours = state.closed_at.map(|c| (c - state.opened_at).max(0) as f64 / 3_600_000.0);
    m.time = Time {
        opened_at: state.opened_at,
        closed_at: state.closed_at,
        hours,
        hours_per_landed: hours.filter(|_| landed > 0).map(|h| h / landed as f64),
    };

    m.first = first(state, &m);
    m.needs_owner = needs_owner(&m);
    let sound = m.finished && m.green == Some(true) && m.set_aside.iter().all(|a| a.kind != "broken");
    m.accept = (sound && !same(&m.tip, &m.base)).then(|| format!("fleetos night accept {}", m.id));
    m.lead = lead(&m);
    m
}

fn work(item: &Item, at: &ItemState) -> Work {
    Work {
        id: item.id,
        title: item.title.clone(),
        text: item.text.clone(),
        after: item.after.clone(),
        attempts: at.attempt,
        sent_back: at.sent_back.iter().map(|(stage, why)| SentBack { stage: stage.clone(), why: why.clone() }).collect(),
        notes: at.notes.iter().filter(|n| !n.starts_with(DID_NOT_HOLD)).cloned().collect(),
        commit: at.commit.clone(),
        usage: at.usage,
        seconds: at.started_at.zip(at.ended_at).map(|(a, b)| (b - a).max(0) / 1000),
    }
}

fn shipped(work: Work, at: &ItemState, probes: Vec<Proof>, closed: bool, counts: bool) -> Shipped {
    let mut gaps = Vec::new();
    let shown = probes.iter().any(|p| p.before == Some(false) && p.after);
    if let Some(why) = at.unprobed.as_deref().filter(|_| !shown) {
        gaps.push(format!("No hidden probe: {}", if why.is_empty() { "its checker gave no reason" } else { why }));
    } else if probes.is_empty() {
        gaps.push("No probe was kept for it: nothing but the suite shows that it does what was asked.".into());
    } else if !shown && probes.iter().any(|p| p.before == Some(true) && p.after) {
        gaps.push(
            "Its probe passed before the change as well, so it does not show that the change did anything.".into(),
        );
    } else if !shown {
        gaps.push("No probe was seen to fail without the change, so none shows that the change did anything.".into());
    }
    for p in probes.iter().filter(|p| !p.after) {
        gaps.push(format!("The probe {} failed with the change.", p.name));
    }
    let left = probes.iter().filter(|p| p.at_end.is_none()).count();
    if closed && left > 0 {
        gaps.push(format!("{left} of its {} not run again on the final commit.", many(probes.len(), "probe was", "probes were")));
    }
    let suite_says = match (&at.run, &at.merge) {
        (Some(r), Some(m)) => {
            if !r.green {
                gaps.push("The suite was not green on its merge.".into());
            }
            if !same(&r.commit, m) {
                gaps.push(format!("The suite ran on {}, not on its merge.", short(&r.commit)));
            }
            format!("{} (on {})", suite_says(r, counts), short(&r.commit))
        }
        (Some(r), None) => suite_says(r, counts),
        (None, _) => {
            gaps.push("No result of the suite is recorded for it.".into());
            "not recorded".into()
        }
    };
    if at.merge.is_none() {
        gaps.push("Its merge commit is not recorded.".into());
    }
    let show = at.merge.as_deref().map(show);
    Shipped { work, merge: at.merge.clone(), run: at.run.clone(), suite_says, probes, shown, gaps, show }
}

/// `-m --first-parent` makes git print what the merge brought in; alone it prints only conflicts.
fn show(merge: &str) -> String {
    format!("git show {merge} -m --first-parent")
}

fn proofs(state: &State, item: u32, at: &ItemState) -> Vec<Proof> {
    let end: Vec<&ProbeRun> =
        state.closed.iter().flat_map(|c| &c.1).filter(|(i, _)| *i == item).map(|(_, p)| p).collect();
    let mut out: Vec<Proof> = at
        .probes
        .iter()
        .map(|p| proof(p, end.iter().find(|e| e.name == p.name).map(|e| e.after)))
        .collect();
    // One known only from the last look still counts, above all when it failed there.
    for e in end {
        if !at.probes.iter().any(|p| p.name == e.name) {
            out.push(proof(e, Some(e.after)));
        }
    }
    out
}

fn proof(p: &ProbeRun, at_end: Option<bool>) -> Proof {
    let says = match (p.before, p.after) {
        (Some(false), true) => "fails without the change, passes with it",
        (Some(true), true) => "passed before the change as well",
        (None, true) => "passes with the change; not run without it",
        (Some(true), false) => "passed before the change and fails with it",
        (_, false) => "fails with the change",
    };
    let end = match at_end {
        Some(true) => "; passes on the final commit",
        Some(false) => "; FAILS on the final commit",
        None => "",
    };
    Proof {
        name: p.name.clone(),
        claim: p.claim.clone(),
        before: p.before,
        after: p.after,
        at_end,
        says: format!("{says}{end}"),
    }
}

fn aside(why: &Aside, items: &[Item], attempts: u32) -> (&'static str, String) {
    match why {
        Aside::Attempts(last) => {
            ("attempts", format!("Used up its tries ({attempts}). What stopped the last one: {last}"))
        }
        Aside::Refused(said) => ("refused", format!("Its worker says it cannot be done as asked: {said}")),
        Aside::Blocked(on) => {
            let name = items.iter().find(|i| i.id == *on).map(|i| format!(" ({})", i.title)).unwrap_or_default();
            ("blocked", format!("It comes after item {on}{name}, which did not land."))
        }
        Aside::Bounds(what) => ("bounds", format!("The night reached its limit: {what}")),
        Aside::Unchecked(what) => ("unchecked", format!("It could not be checked, so it did not land: {what}")),
        Aside::Broken(what) => ("broken", format!("It landed and no longer works. Its change is still on the line. {what}")),
        Aside::TakenOut(what) => ("taken_out", format!("It had landed and was taken out again: {what}")),
    }
}

fn stage(state: &State, item: &Item, at: &ItemState) -> String {
    let on: Vec<String> = item
        .after
        .iter()
        .filter(|a| state.items.get(a).is_none_or(|s| s.stage != Stage::Landed))
        .map(u32::to_string)
        .collect();
    match at.stage {
        Stage::Waiting if !on.is_empty() => format!("waiting for item {}", on.join(", ")),
        Stage::Waiting => "not started".into(),
        Stage::Working if at.sent_back.is_empty() => "being worked on".into(),
        Stage::Working => "sent back, being worked on again".into(),
        Stage::Checking => "being checked".into(),
        Stage::Ready => "checked, waiting to land".into(),
        Stage::Landed => "landed".into(),
        Stage::Aside(_) => "set aside".into(),
    }
}

fn first(state: &State, m: &Morning) -> Vec<String> {
    let mut out = Vec::new();
    match (&state.closed, m.unfinished.len()) {
        (None, 0) => out.push(
            "The final check has not run: every item has ended, but nothing here is confirmed on the final commit."
                .into(),
        ),
        (None, n) => out.push(format!(
            "This night is not over: {} not ended yet, and the final check has not run.",
            many(n, "item has", "items have")
        )),
        (Some(_), n) if n > 0 => {
            out.push(format!("The night was closed with {} not ended.", many(n, "item", "items")));
        }
        _ => {}
    }
    if let Some((run, _)) = &state.closed {
        if !same(&run.commit, &m.tip) {
            out.push(format!(
                "The final suite ran on {}, not on the final commit {}.",
                short(&run.commit),
                short(&m.tip)
            ));
        } else if !run.green {
            out.push(format!("The suite is not green on the final commit: {}.", suite_says(run, m.counts_tests)));
        }
        if let Some(b) = &m.suite_before
            && m.counts_tests
            && run.passed < b.passed
        {
            out.push(format!(
                "Fewer tests pass than before the night: {} now, {} before.",
                run.passed, b.passed
            ));
        }
    }
    if state.paused_until.is_some() && state.closed.is_none() {
        out.push("The night is paused.".into());
    }
    out
}

fn needs_owner(m: &Morning) -> Vec<String> {
    let mut out = Vec::new();
    let of = |kind: &str| -> Vec<u32> { m.set_aside.iter().filter(|a| a.kind == kind).map(|a| a.work.id).collect() };
    let mut say = |ids: Vec<u32>, one: &str, more: &str| {
        if !ids.is_empty() {
            let list: Vec<String> = ids.iter().map(u32::to_string).collect();
            let what = if ids.len() == 1 { one } else { more };
            out.push(format!("{} {}: {what}", if ids.len() == 1 { "Item" } else { "Items" }, list.join(", ")));
        }
    };
    say(
        of("broken"),
        "landed, but no longer works on the final commit. Fix it or take it out before you accept.",
        "landed, but no longer work on the final commit. Fix them or take them out before you accept.",
    );
    say(
        of("refused"),
        "the worker says it cannot be done as asked. Say it in another way, or drop it.",
        "the workers say these cannot be done as asked. Say them in another way, or drop them.",
    );
    say(
        of("attempts"),
        "used up its tries. Read what stopped it; it may need a decision from you.",
        "used up their tries. Read what stopped them; they may need a decision from you.",
    );
    say(
        of("unchecked"),
        "no check could show whether it works. Its branch is kept: look at it yourself.",
        "no check could show whether they work. Their branches are kept: look at them yourself.",
    );
    say(
        of("taken_out"),
        "was taken out again after it landed. Hand it in again if you still want it.",
        "were taken out again after they landed. Hand them in again if you still want them.",
    );
    let left = [of("blocked"), of("bounds")].concat();
    say(
        left,
        "was not done, for a reason outside it. Hand it in again for another night.",
        "were not done, for reasons outside them. Hand them in again for another night.",
    );
    say(
        m.shipped.iter().filter(|s| !s.shown).map(|s| s.work.id).collect(),
        "shipped without a probe that shows the change works. Look at it yourself.",
        "shipped without a probe that shows the change works. Look at them yourself.",
    );
    if m.finished {
        say(
            m.shipped.iter().filter(|s| s.shown && s.probes.iter().any(|p| p.at_end.is_none())).map(|s| s.work.id).collect(),
            "a probe of it could not be used on the final commit. Look at it yourself.",
            "probes of them could not be used on the final commit. Look at them yourself.",
        );
    }
    if m.finished && m.green != Some(true) {
        out.insert(0, "The final commit is not confirmed green. Do not accept it as it is.".into());
    }
    out
}

fn lead(m: &Morning) -> String {
    let tip = match m.green {
        Some(true) if m.shipped.is_empty() => "the suite passes on the final commit",
        Some(true) => "the full suite passes on the final commit",
        Some(false) => "the suite is NOT green on the final commit",
        None => "the suite has not run on the final commit",
    };
    let needs = match m.needs_owner.len() {
        0 => "nothing needs you".to_string(),
        1 => "1 thing needs you".to_string(),
        n => format!("{n} things need you"),
    };
    let so_far = if m.finished { "" } else { " so far" };
    format!("{} of {} shipped{so_far}, {tip}, and {needs}.", m.shipped.len(), many(m.total, "item", "items"))
}

fn suite_says(run: &SuiteRun, counts: bool) -> String {
    let mut s = match (run.green, counts) {
        (true, true) => format!("green, {} passed", run.passed),
        (true, false) => "green (its command tells only that it passed, not how many tests)".into(),
        (false, _) if run.failed.is_empty() => "not green: it did not run to its end".into(),
        (false, _) => format!("not green, {} failed that did not before", run.failed.len()),
    };
    if !run.known.is_empty() {
        s.push_str(&format!(", {} failing since before the night", run.known.len()));
    }
    if !run.flaky.is_empty() {
        s.push_str(&format!(", {} flaky", run.flaky.len()));
    }
    s
}

// ---- words and numbers for all three forms

fn many(n: usize, one: &str, more: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { more })
}

/// Commits compare by the shorter of the two: a short hash names the same commit.
fn same(a: &str, b: &str) -> bool {
    a == b || (a.len().min(b.len()) >= 7 && (a.starts_with(b) || b.starts_with(a)))
}

fn short(commit: &str) -> String {
    let s: String = commit.chars().take(10).collect();
    if s.is_empty() { "an unknown commit".into() } else { s }
}

/// Dollars, never less than they were.
fn dollars(usd: f64) -> String {
    format!("${:.2}", (usd * 100.0 - 1e-6).ceil().max(0.0) / 100.0)
}

/// Hours, or minutes below one, never less than they were.
fn hours(h: f64) -> String {
    if h < 1.0 {
        return format!("{} min", (h * 60.0 - 1e-6).ceil().max(0.0));
    }
    format!("{:.1} h", (h * 10.0 - 1e-6).ceil() / 10.0)
}

fn spent(s: &Spend) -> String {
    match (s.usage.cost_usd, s.unpriced_items) {
        (Some(c), 0) => dollars(c),
        (Some(c), n) => format!("at least {} ({} no price)", dollars(c), many(n, "item's agents gave", "items' agents gave")),
        (None, 0) => "nothing recorded".into(),
        (None, _) => "not known: the agents gave no price".into(),
    }
}

/// Everything else in one table: name and value.
fn facts(m: &Morning) -> Vec<(&'static str, String)> {
    let u = &m.spend.usage;
    let none = || "no change landed".to_string();
    let mut out = vec![
        ("Spent", spent(&m.spend)),
        (
            "Per landed change",
            m.spend.per_landed_usd.map_or_else(
                || if m.spend.usage.cost_usd.is_none() { "not known".into() } else { none() },
                |c| if m.spend.unpriced_items > 0 { format!("at least {}", dollars(c)) } else { dollars(c) },
            ),
        ),
        (
            "Tokens",
            format!(
                "{} in, {} out, {} cached",
                thousands(u.input_tokens),
                thousands(u.output_tokens),
                thousands(u.cached_tokens)
            ),
        ),
        ("Opened", when(m.time.opened_at)),
        ("Closed", m.time.closed_at.map_or_else(|| "not yet".into(), when)),
    ];
    if let Some(h) = m.time.hours {
        out.push(("Took", hours(h)));
        out.push(("Time per landed change", m.time.hours_per_landed.map_or_else(none, hours)));
    }
    if m.restarts > 0 {
        out.push(("Engine restarts", m.restarts.to_string()));
    }
    out.push(("Started from", format!("{} ({})", short(&m.base), m.target)));
    out.push((if m.finished { "Final commit" } else { "Latest commit" }, format!("{} ({})", short(&m.tip), m.branch)));
    out
}

/// The commands to test the final commit by hand, in a directory of its own.
fn by_hand(m: &Morning) -> Option<String> {
    if m.suite.is_empty() || m.tip.is_empty() {
        return None;
    }
    let dir = format!("/tmp/night-{}", m.id);
    Some(format!(
        "git -C {} worktree add --detach {} {}\ncd {} && {}",
        quoted(&m.repo),
        quoted(&dir),
        m.tip,
        quoted(&dir),
        m.suite
    ))
}

fn quoted(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn thousands(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `2026-12-26 21:04 UTC`.
fn when(ms: i64) -> String {
    let minutes = ms.div_euclid(60_000);
    let (days, minute) = (minutes.div_euclid(1440), minutes.rem_euclid(1440));
    // Days to a date, by Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year}-{month:02}-{day:02} {:02}:{:02} UTC", minute / 60, minute % 60)
}

/// Text of agents and tests without terminal escapes, control characters and marks that turn the
/// direction of what follows.
fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                Some(']') => while chars.next().is_some_and(|c| c != '\u{7}' && c != '\u{1b}') {},
                _ => {}
            },
            '\n' | '\t' => out.push(c),
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn one_line(s: &str) -> String {
    clean(s).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Items by where they are, for one line of counts.
fn counts(state: &State) -> BTreeMap<&'static str, usize> {
    let mut out = BTreeMap::new();
    for i in state.items.values() {
        let k = match i.stage {
            Stage::Waiting => "waiting",
            Stage::Working => "working",
            Stage::Checking => "checking",
            Stage::Ready => "ready",
            Stage::Landed => "landed",
            Stage::Aside(_) => "set aside",
        };
        *out.entry(k).or_default() += 1;
    }
    out
}

fn role(r: Role) -> &'static str {
    match r {
        Role::Worker => "working",
        Role::Checker => "checking",
    }
}
