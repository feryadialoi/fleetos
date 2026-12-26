//! The morning report (specs/night-shift.md R-015).
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use fleetos_night::report::{DID_NOT_HOLD, Morning, html, markdown, morning, progress};
use fleetos_night::*;

const T0: i64 = 1_798_317_840_000; // 2026-12-26 20:44 UTC

fn hash(n: u32) -> String {
    format!("{n:x}").repeat(40)[..40].to_string()
}

fn run(commit: &str, passed: usize) -> SuiteRun {
    SuiteRun { commit: commit.into(), green: true, passed, seconds: 60, ..SuiteRun::default() }
}

fn probe(name: &str, before: Option<bool>, after: bool) -> ProbeRun {
    ProbeRun { name: name.into(), claim: format!("{name} holds"), before, after }
}

struct Night {
    log: Vec<Entry>,
    at: i64,
}

impl Night {
    fn new(titles: &[&str]) -> Night {
        let items = titles
            .iter()
            .enumerate()
            .map(|(i, t)| Item { id: i as u32 + 1, title: (*t).into(), text: format!("{t}\nand more"), after: vec![] })
            .collect();
        let plan = Plan {
            id: "n1".into(),
            repo: "/home/me/my app".into(),
            target: "main".into(),
            base: hash(10),
            items,
            settings: Settings { suite: "cargo test".into(), format: SuiteFormat::Cargo, ..Settings::default() },
        };
        let mut n = Night { log: Vec::new(), at: T0 };
        n.ev(Event::Opened { plan });
        n.ev(Event::Baseline { run: run(&hash(10), 440) });
        n
    }
    fn ev(&mut self, event: Event) {
        self.log.push(Entry { at: self.at, event });
        self.at += 60_000;
    }
    fn hand_in(&mut self, item: u32, cost: Option<f64>) {
        self.ev(Event::Started { item, tip: hash(10) });
        self.ev(Event::Turn { item, role: Role::Worker, agent: "a".into(), task: "t".into() });
        let usage = Usage { input_tokens: 120_000, output_tokens: 9000, cached_tokens: 1_000_000, cost_usd: cost };
        self.ev(Event::TurnEnded { item, role: Role::Worker, outcome: "done".into(), usage, seconds: 50 });
        self.ev(Event::HandedIn { item, commit: hash(item) });
    }
    fn land(&mut self, item: u32, probes: Vec<ProbeRun>) {
        self.hand_in(item, Some(1.001));
        self.checked(item, probes, vec![], vec![]);
        self.landed(item);
    }
    fn checked(&mut self, item: u32, probes: Vec<ProbeRun>, notes: Vec<String>, accepted: Vec<String>) {
        self.ev(Event::Checked { item, commit: hash(item), probes, notes, accepted, unprobed: None });
    }
    fn landed(&mut self, item: u32) {
        let merge = hash(item + 1000);
        self.ev(Event::Landed { item, commit: hash(item), run: run(&merge, 440 + item as usize), merge });
    }
    fn aside(&mut self, item: u32, why: Aside) {
        self.ev(Event::SetAside { item, why });
    }
    fn state(&self) -> State {
        State::fold(&self.log)
    }
    fn close(&mut self, change: impl FnOnce(&mut SuiteRun), probes: Vec<(u32, ProbeRun)>) {
        let tip = self.state().tip;
        let mut run = run(&tip, 460);
        change(&mut run);
        self.ev(Event::Closed { tip, run, probes });
    }
}

/// In how many of the three lists each item is.
fn places(m: &Morning) -> BTreeMap<u32, usize> {
    let mut out = BTreeMap::new();
    let all = m.shipped.iter().map(|s| s.work.id).chain(m.set_aside.iter().map(|s| s.work.id));
    all.chain(m.unfinished.iter().map(|u| u.work.id)).for_each(|id| *out.entry(id).or_default() += 1);
    out
}

/// A night with some of everything, and text that tries to break out of the page.
fn full() -> Night {
    let mut n = Night::new(&[
        "Reading mail marks it read once",
        "Show the exact model in the console",
        "Tidy the names in the store",
        "Let `fleetos update` say what changed",
        "Keep a worker's pane when it restarts, also when the pane was moved to another window by hand",
        "Move the console to a new terminal library",
        "Export the messages of a day as a file",
        "Drop the old wire format",
        "<script>alert(1)</script> **bold** [x](http://evil) \u{1b}[31mred\u{202e}",
        "Cache the mesh certificates",
    ]);
    let bad = Some(false);
    n.land(1, vec![probe("mail::read_twice_marks_once", bad, true), probe("mail::two_readers", bad, true)]);
    n.hand_in(2, Some(2.25));
    n.ev(Event::SentBack { item: 2, stage: "check".into(), why: "Tried: a worker started with `--model x`.\nExpected: x in its row.\nGot: an empty cell.".into(), attempt: 1 });
    n.ev(Event::HandedIn { item: 2, commit: hash(2) });
    n.checked(
        2,
        vec![probe("console::shows_model", bad, true)],
        vec![format!("{DID_NOT_HOLD}the row wraps at 80 columns"), "The label is cut at 24 signs.".into()],
        vec!["top::rows_have_five_cells".into()],
    );
    n.landed(2);
    n.land(3, vec![]);
    n.land(4, vec![probe("update::prints_changes", Some(true), true)]);
    n.hand_in(5, None);
    for a in 1..=3 {
        n.ev(Event::SentBack { item: 5, stage: "suite".into(), why: format!("rex::panes_stay fails, try {a}"), attempt: a });
    }
    n.aside(5, Aside::Attempts("rex::panes_stay fails: expected 1 pane, got 2".into()));
    n.aside(6, Aside::Refused("the library named in the item no longer exists".into()));
    n.aside(7, Aside::Blocked(6));
    n.aside(8, Aside::TakenOut("its merge broke the probe of item 1".into()));
    n.land(9, vec![probe("</code><img src=x onerror=alert(1)>", bad, true)]);
    n.aside(10, Aside::Bounds("the cap of $20 was reached".into()));
    n.ev(Event::Restarted);
    n.ev(Event::Note { text: "Two changes failed together; the line found item 5 at fault.".into() });
    n.close(
        |r| r.flaky.push("mesh::reconnects".into()),
        vec![(1, probe("mail::read_twice_marks_once", None, true)), (1, probe("mail::two_readers", None, true)), (2, probe("console::shows_model", None, true)), (4, probe("update::prints_changes", None, true)), (9, probe("</code><img src=x onerror=alert(1)>", None, true))],
    );
    n
}

// spec: night-shift.AC-020
#[test]
fn every_item_is_in_exactly_one_list() {
    let n = full();
    // At the end, and wherever the night may be read before it.
    for upto in 1..=n.log.len() {
        let m = morning(&State::fold(&n.log[..upto]));
        assert_eq!(places(&m), (1..=10).map(|i| (i, 1)).collect(), "after {upto} events");
        assert_eq!(m.finished, upto == n.log.len());
        assert_eq!(m.accept.is_some(), m.finished);
    }
    let m = morning(&n.state());
    assert!(m.unfinished.is_empty());
    assert_eq!(m.shipped.iter().map(|s| s.work.id).collect::<Vec<_>>(), [1, 2, 3, 4, 9]);
    assert_eq!(m.lead, "5 of 10 items shipped, the full suite passes on the final commit, and 5 things need you.");
    for text in [markdown(&m), html(&m)] {
        for i in 1..=10 {
            assert!(text.contains(&format!("\n### {i}. ")) || text.contains(&format!("id=\"item-{i}\"")), "{i}");
        }
    }
}

#[test]
fn proof_says_what_it_lacks() {
    let m = morning(&full().state());
    let of = |id: u32| m.shipped.iter().find(|s| s.work.id == id).unwrap();
    assert!(of(1).shown && of(1).gaps.is_empty(), "{:?}", of(1).gaps);
    assert_eq!(of(1).probes[0].says, "fails without the change, passes with it; passes on the final commit");
    assert_eq!(of(1).show.as_deref(), Some(format!("git show {} -m --first-parent", hash(1001)).as_str()));
    assert!(!of(3).shown && of(3).gaps[0].starts_with("No probe"));
    assert!(!of(4).shown && of(4).gaps[0].contains("passed before the change as well"));
    assert!(m.needs_owner.iter().any(|n| n.starts_with("Items 3, 4: shipped without a probe")));
    let (md, page) = (markdown(&m), html(&m));
    for t in [&md, &page] {
        assert!(t.contains("No probe was kept for it") && t.contains("passed before the change as well"));
        assert!(t.contains(&format!("git show {}", hash(1001))));
    }
    assert_eq!(m.claims_not_held.len(), 1);
    assert_eq!(m.claims_not_held[0].text, "the row wraps at 80 columns");
    assert_eq!(of(2).work.notes, ["The label is cut at 24 signs."]);
    assert_eq!(m.accepted_edits[0].text, "top::rows_have_five_cells");
}

#[test]
fn an_unfinished_night_says_so_first() {
    let mut n = Night::new(&["a", "b"]);
    n.land(1, vec![probe("p", Some(false), true)]);
    n.hand_in(2, None);
    let m = morning(&n.state());
    assert!(m.first[0].starts_with("This night is not over: 1 item has not ended yet"), "{:?}", m.first);
    assert!(m.lead.starts_with("1 of 2 items shipped so far, the suite has not run"), "{}", m.lead);
    assert_eq!((m.accept.clone(), m.unfinished[0].stage.as_str()), (None, "being checked"));
    let md = markdown(&m);
    assert!(md.find("not over").unwrap() < md.find("## Shipped").unwrap());
    n.aside(2, Aside::Refused("no".into()));
    assert!(morning(&n.state()).first[0].starts_with("The final check has not run"));
}

#[test]
fn a_bad_end_is_not_called_shipped_or_green() {
    let mut n = Night::new(&["a", "b"]);
    n.land(1, vec![probe("p", Some(false), true)]);
    n.land(2, vec![probe("q", Some(false), true)]);
    let mut red = Night { log: n.log.clone(), at: n.at };
    n.close(|_| {}, vec![(1, probe("p", None, false)), (2, probe("q", None, true))]);
    let m = morning(&n.state());
    assert_eq!((m.shipped.len(), m.set_aside[0].kind, m.accept.clone()), (1, "broken", None));
    assert!(m.needs_owner[0].contains("no longer works on the final commit"));

    red.close(|r| {
        r.green = false;
        r.passed = 430;
        r.failed = vec!["x::y".into()];
        r.tail = "\u{1b}[31mboom\u{1b}[0m".into();
    }, vec![]);
    let m = morning(&red.state());
    assert!(m.lead.contains("NOT green") && m.accept.is_none(), "{}", m.lead);
    assert!(m.first[0].contains("1 failed") && m.first[1].contains("Fewer tests pass"), "{:?}", m.first);
    assert!(m.shipped[0].gaps[0].contains("not run again"), "{:?}", m.shipped[0].gaps);
    assert!(markdown(&m).contains("\nboom\n"));

    let mut n = Night::new(&["a"]);
    n.land(1, vec![probe("p", Some(false), true)]);
    n.close(|r| r.commit = hash(7), vec![(1, probe("p", None, true))]);
    let m = morning(&n.state());
    assert!(m.green.is_none() && m.first[0].contains("not on the final commit") && m.accept.is_none());
}

#[test]
fn numbers_are_never_rounded_to_the_better() {
    let md = markdown(&morning(&full().state()));
    // 4 x 1.001 + 2.25 = 6.254 for 5 landed, and item 5's agent gave no price.
    assert!(md.contains("| Spent | at least $6.26 (1 item's agents gave no price) |"), "{md}");
    assert!(md.contains("| Per landed change | at least $1.26 |"), "{md}");
    assert!(md.contains("| Opened | 2026-12-26 20:44 UTC |"), "{md}");
    let mut n = Night::new(&["a"]);
    n.aside(1, Aside::Refused("no".into()));
    n.close(|_| {}, vec![]);
    let m = morning(&n.state());
    assert_eq!((m.accept.clone(), m.spend.per_landed_usd, m.time.hours_per_landed), (None, None, None));
    assert!(m.lead.starts_with("0 of 1 item shipped"));
}

#[test]
fn text_of_the_night_is_only_text() {
    let m = morning(&full().state());
    let page = html(&m);
    assert!(!page.contains("<script") && !page.contains("<img") && !page.contains('\u{1b}') && !page.contains('\u{202e}'));
    assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!page.contains("src=\"") && !page.contains("url("), "nothing is loaded from elsewhere");
    let md = markdown(&m);
    assert!(md.contains(r"\<script\>alert(1)\</script\> \*\*bold\*\* \[x\](http:"), "{md}");
    assert!(!md.contains('\u{1b}') && !md.contains('\u{202e}'));
    serde_json::to_string(&m).unwrap();
}

#[test]
fn progress_is_short_and_plain() {
    let mut titles = vec!["a \u{1b}[2J title"; 100];
    titles[0] = "first";
    let mut n = Night::new(&titles);
    n.land(1, vec![]);
    (2..=80).for_each(|i| n.hand_in(i, Some(0.1)));
    n.ev(Event::Paused { until: (T0 + 7_200_000) / 1000 + 36_000, why: "usage".into() });
    let p = progress(&n.state(), T0 + 7_200_000);
    assert!(p.contains("1 landed   0 ready   79 checking   0 working   20 waiting   0 set aside"), "{p}");
    assert!(p.contains("2h00m in, spent") && p.contains("(in 10h00m)") && p.contains("and 55 more"), "{p}");
    assert!(p.lines().count() < 40 && !p.contains('\u{1b}'), "{p}");
    let p = progress(&full().state(), T0);
    assert!(p.contains("To take it: fleetos night accept n1") && p.contains("Set aside:"), "{p}");
    assert_eq!(progress(&State::default(), 0), "This night has no plan yet.\n");
}

/// Writes the pages to look at: `NIGHT_SAMPLE=<dir> cargo test -p fleetos-night --test report`.
#[test]
fn sample() {
    let Some(dir) = std::env::var_os("NIGHT_SAMPLE").map(std::path::PathBuf::from) else { return };
    let n = full();
    for (name, upto) in [("done", n.log.len()), ("going", n.log.len() - 12)] {
        let s = State::fold(&n.log[..upto]);
        let m = morning(&s);
        std::fs::write(dir.join(format!("{name}.html")), html(&m)).unwrap();
        std::fs::write(dir.join(format!("{name}.md")), markdown(&m)).unwrap();
        std::fs::write(dir.join(format!("{name}.txt")), progress(&s, T0 + 3_000_000)).unwrap();
    }
}
