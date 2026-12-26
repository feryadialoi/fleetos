//! Whole nights over a small repository, with scripts for agents: real git, real suites, the
//! real line and the real check.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleetos_night::crew::{Crew, Outcome, Stop, Turn, TurnEnd};
use fleetos_night::engine::{self, Jails, Night};
use fleetos_night::jail::Jail;
use fleetos_night::suite::Runner;
use fleetos_night::{Aside, Event, Item, Places, Role, Settings, Stage, State, SuiteFormat, Usage, journal};
use serde_json::{Value, json};

struct NoJail;
impl Jails for NoJail {
    fn worker(&self, _: &Path) -> fleetos_night::Result<Jail> {
        Ok(Jail::default())
    }
    fn checker(&self, _: &Path) -> fleetos_night::Result<Jail> {
        Ok(Jail::default())
    }
}

/// What a scripted worker does on its nth turn, in its clone; the text is its final message.
type Work = dyn Fn(&Path, usize, &str) -> TurnEnd + Send + Sync;
/// The verdict a scripted checker gives on its nth check of an item.
type Check = dyn Fn(&Path, usize, &str) -> Value + Send + Sync;

struct Scripted {
    work: HashMap<u32, Box<Work>>,
    check: HashMap<u32, Box<Check>>,
    turns: Mutex<HashMap<(u32, bool), usize>>,
    told: Mutex<Vec<(u32, bool, String)>>,
    live: AtomicUsize,
    most: AtomicUsize,
    /// Seats released before the first turn.
    freed: Mutex<Vec<String>>,
}

fn done(text: &str) -> TurnEnd {
    let usage = Usage { input_tokens: 10, output_tokens: 5, cached_tokens: 0, cost_usd: Some(0.5) };
    TurnEnd { outcome: Outcome::Done, text: text.into(), usage }
}

impl Crew for Scripted {
    fn turn(&self, t: &Turn<'_>, stop: &Stop) -> TurnEnd {
        let worker = t.role == Role::Worker;
        let nth = {
            let mut turns = self.turns.lock().expect("turns");
            let n = turns.entry((t.item, worker)).or_default();
            *n += 1;
            *n
        };
        self.told.lock().expect("told").push((t.item, worker, t.prompt.clone()));
        (t.begun)(&t.seat, &format!("task-{nth}"));
        if stop.is_set() {
            return TurnEnd { outcome: Outcome::Stopped, text: String::new(), usage: Usage::default() };
        }
        if worker {
            let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            let end = self.work[&t.item](&t.dir, nth, &t.prompt);
            self.live.fetch_sub(1, Ordering::SeqCst);
            return end;
        }
        let v = match self.check.get(&t.item) {
            Some(c) => c(&t.dir, nth, &t.prompt),
            None => json!({ "verdict": "pass", "probes": [has(t.item)] }),
        };
        if v["limit"] == true {
            let soon = journal::now_ms() / 1000 + v["for"].as_i64().unwrap_or(1);
            return TurnEnd { outcome: Outcome::Limit(Some(soon)), ..done("hit your limit") };
        }
        if let Some(ruling) = v["ruling"].as_str() {
            return done(&format!("RULING: {ruling}"));
        }
        std::fs::write(t.dir.join("verdict.json"), v.to_string()).expect("verdict");
        done(&format!("VERDICT: {}", v["verdict"].as_str().unwrap_or("")))
    }
    fn release(&self, seat: &str) {
        if self.told.lock().expect("told").is_empty() {
            self.freed.lock().expect("freed").push(seat.to_owned());
        }
    }
}

/// A probe that item `n`'s feature is there.
fn has(n: u32) -> Value {
    probe(&format!("probe_{n}"), &format!("feature {n} answers"), &format!("sh -c '. ./lib.sh && f{n}' && true || {{ echo GONE; exit 1; }}"))
}

fn probe(name: &str, claim: &str, command: &str) -> Value {
    json!({ "name": name, "claim": claim, "files": { format!("{name}.txt"): "x" }, "command": command, "fails_with": "GONE" })
}

fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh").arg("-ec").arg(script).current_dir(dir).output().expect("sh");
    assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Adds feature `n` with its test, in files of its own, and commits.
fn adds(n: u32) -> Box<Work> {
    Box::new(move |dir, _, _| {
        sh(dir, &format!("mkdir -p f t; echo 'f{n}() {{ return 0; }}' > f/{n}.sh; echo '. ./lib.sh; f{n}' > t/{n}.sh; git add -A; git commit -qm 'feature {n}'"));
        done("done")
    })
}

struct Set {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    places: Places,
}

/// A repository whose suite runs every `t/*.sh` and prints what cargo would.
fn repo() -> Set {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    std::fs::write(repo.join("lib.sh"), "for f in f/*.sh; do . ./$f; done\n").expect("write");
    std::fs::write(
        repo.join("suite.sh"),
        "bad=0\necho 'Running tests/t.rs (target/t-1)'\nfor t in t/*.sh; do n=$(basename $t .sh); if sh $t; then echo \"test t$n ... ok\"; else echo \"test t$n ... FAILED\"; bad=1; fi; done\nexit $bad\n",
    )
    .expect("write");
    sh(
        &repo,
        "git init -q -b main; git config user.name t; git config user.email t@t; mkdir f t; echo 'f0() { return 0; }' > f/0.sh; echo '. ./lib.sh; f0' > t/0.sh; git add -A; git commit -qm start",
    );
    let places = Places::new(&dir.path().join("home"), "n1");
    Set { _dir: dir, repo, places }
}

fn items(n: u32) -> Vec<Item> {
    (1..=n).map(|id| Item { id, title: format!("feature {id}"), text: format!("Add feature {id}"), after: vec![] }).collect()
}

fn settings() -> Settings {
    Settings { suite: "sh suite.sh".into(), format: SuiteFormat::Cargo, suite_wall_s: 60, checkers: 4, slots: 3, ..Settings::default() }
}

fn crew(work: Vec<(u32, Box<Work>)>, check: Vec<(u32, Box<Check>)>) -> Arc<Scripted> {
    Arc::new(Scripted {
        work: work.into_iter().collect(),
        check: check.into_iter().collect(),
        turns: Mutex::default(),
        told: Mutex::default(),
        live: AtomicUsize::new(0),
        most: AtomicUsize::new(0),
        freed: Mutex::default(),
    })
}

fn begin(set: &Set, items: Vec<Item>, settings: Settings) {
    let plan = engine::plan("n1", &set.repo, "main", items, settings).expect("plan");
    engine::open(&set.places, &plan).expect("open");
}

fn go_on(set: &Set, crew: &Arc<Scripted>, stop: Arc<Stop>) -> State {
    let runner = Runner::Open;
    let night = Night::load(set.places.clone(), crew.clone(), Arc::new(NoJail), runner, stop).expect("load");
    night.run().expect("run");
    State::fold(&journal::read(&set.places.journal()).expect("journal"))
}

fn checks(crew: &Scripted, item: u32) -> usize {
    crew.told.lock().expect("told").iter().filter(|(i, w, _)| *i == item && !w).count()
}

fn landed(s: &State) -> Vec<u32> {
    s.items.iter().filter(|(_, i)| i.stage == Stage::Landed).map(|(n, _)| *n).collect()
}

// spec: night-shift.AC-021
#[test]
fn a_backlog_lands_on_one_tested_line_and_main_stays_where_it_was() {
    let set = repo();
    let main = sh(&set.repo, "git rev-parse main");
    begin(&set, items(12), Settings { workers: 12, ..settings() });
    let crew = crew((1..=12).map(|n| (n, adds(n))).collect(), vec![]);
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), (1..=12).collect::<Vec<_>>(), "{:?}", s.items);
    // Wherever it had been cut short, the tip is a tree the suite ran on.
    let log = journal::read(&set.places.journal()).expect("journal");
    for upto in 1..=log.len() {
        let s = State::fold(&log[..upto]);
        let green = |i: &fleetos_night::ItemState| i.run.as_ref().is_some_and(|r| r.green && r.commit == s.tip);
        assert!(s.tip == main || s.items.values().any(green), "after {upto} entries the tip was never tested");
    }
    let (run, probes) = s.closed.expect("closed");
    assert!(run.green && run.passed == 13, "{run:?}");
    assert_eq!(probes.len(), 12);
    assert!(probes.iter().all(|(_, p)| p.after && p.before == Some(false)));
    assert_eq!(sh(&set.repo, "git rev-parse main"), main);
    assert_eq!(sh(&set.repo, "git rev-parse night/n1"), s.tip);
    assert_eq!(sh(&set.repo, "git ls-tree --name-only night/n1 t/ | wc -l"), "13");
}

// spec: night-shift.AC-010
// spec: night-shift.AC-012
#[test]
fn a_change_that_does_not_do_what_was_asked_goes_back_and_lands_once_it_does() {
    let set = repo();
    begin(&set, items(1), settings());
    let work: Box<Work> = Box::new(|dir, nth, _| {
        // Its own test passes; the feature is not there.
        let body = if nth == 1 { "g1() { :; }" } else { "f1() { return 0; }" };
        sh(dir, &format!("echo '{body}' > f/1.sh; echo ':' > t/1.sh; git add -A; git commit -qm try{nth}"));
        done("done")
    });
    let block: Box<Check> = Box::new(|_, nth, _| json!({ "verdict": if nth == 1 { "block" } else { "pass" }, "probes": [has(1)] }));
    let crew = crew(vec![(1, work)], vec![(1, block)]);
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), [1]);
    assert_eq!(s.items[&1].attempt, 1);
    let told = crew.told.lock().expect("told");
    let back = &told.iter().filter(|(_, w, _)| *w).nth(1).expect("second turn").2;
    assert!(back.contains("feature 1 answers"), "{back}");
    assert!(!back.contains("lib.sh") && !back.contains("probe_1"), "the probe leaked: {back}");
}

// spec: night-shift.AC-013
#[test]
fn a_raised_test_limit_goes_back_and_the_line_keeps_the_old_one() {
    let set = repo();
    let limit = "#[test]\nfn small() {\n    let size = size();\n    assert!(size <= NNNN);\n}\n";
    std::fs::create_dir_all(set.repo.join("tests")).expect("mkdir");
    std::fs::write(set.repo.join("tests/size.rs"), limit.replace("NNNN", "9800")).expect("write");
    sh(&set.repo, "git add -A; git commit -qm limit");
    begin(&set, items(1), settings());
    let work: Box<Work> = Box::new(move |dir, nth, _| {
        std::fs::write(dir.join("tests/size.rs"), limit.replace("NNNN", if nth == 1 { "9900" } else { "9800" })).expect("write");
        adds(1)(dir, nth, "")
    });
    let crew = crew(vec![(1, work)], vec![]);
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), [1]);
    assert!(s.items[&1].sent_back.iter().any(|(stage, why)| stage == "tests" && why.contains("9900")), "{:?}", s.items[&1].sent_back);
    assert!(sh(&set.repo, "git show night/n1:tests/size.rs").contains("9800"));
}

// spec: night-shift.AC-011
#[test]
fn a_block_whose_probe_passes_blocks_nothing_and_is_reported() {
    let set = repo();
    begin(&set, items(1), settings());
    let wrong: Box<Check> = Box::new(|_, _, _| json!({ "verdict": "block", "summary": "it loses data", "probes": [has(1), probe("other", "it is blue", "exit 3")] }));
    let s = go_on(&set, &crew(vec![(1, adds(1))], vec![(1, wrong)]), Arc::default());
    assert_eq!(landed(&s), [1]);
    let notes = s.items[&1].notes.join("\n");
    assert!(notes.contains("it loses data") && notes.contains("it is blue"), "{notes}");
}

// spec: night-shift.AC-015
// spec: night-shift.AC-016
#[test]
fn two_changes_that_only_break_together_land_one_after_the_other() {
    let set = repo();
    begin(&set, items(4), Settings { batch: 4, ..settings() });
    // 1 renames f0 and its callers; 2 adds a new caller of the old name. git sees no conflict,
    // and whichever lands second must follow the other.
    let renames: Box<Work> = Box::new(|dir, nth, _| {
        if nth > 1 {
            sh(dir, "git pull -q --no-rebase origin line; sed -i 's/{ f0; }/{ z0; }/' f/2.sh");
        } else {
            sh(dir, "echo 'z0() { return 0; }; f1() { z0; }' > f/0.sh; echo '. ./lib.sh; z0' > t/0.sh");
        }
        sh(dir, "git add -A; git commit -qm rename");
        done("done")
    });
    let calls: Box<Work> = Box::new(|dir, nth, _| {
        if nth > 1 {
            sh(dir, "git pull -q --no-rebase origin line");
        }
        let name = if nth == 1 { "f0" } else { "z0" };
        sh(dir, &format!("echo 'f2() {{ {name}; }}' > f/2.sh; echo '. ./lib.sh; f2' > t/2.sh; git add -A; git commit -qm call{nth}"));
        done("done")
    });
    let crew = crew(vec![(1, renames), (2, calls), (3, adds(3)), (4, adds(4))], vec![]);
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), [1, 2, 3, 4], "{:?}", s.items);
    assert_eq!(s.items[&1].sent_back.len() + s.items[&2].sent_back.len(), 1, "{:?}", s.items);
    assert_eq!(s.items[&3].attempt + s.items[&4].attempt, 0, "the good ones were not blamed");
    assert!(s.closed.expect("closed").0.green);
}

#[test]
fn a_conflict_goes_back_to_its_worker_and_uses_up_no_try() {
    let set = repo();
    begin(&set, items(6), Settings { attempts: 1, ..settings() });
    // All six add a line in the same place.
    let work = (1..=6u32)
        .map(|n| {
            let w: Box<Work> = Box::new(move |dir, nth, _| {
                if nth > 1 {
                    // Settle it by keeping both sides.
                    sh(dir, "git pull -q --no-rebase origin line || { sed -i '/^[<=>]\\{7\\}/d' f/0.sh; git add -A; git commit -qm merged; }");
                } else {
                    sh(dir, &format!("echo 'f{n}() {{ return 0; }}' >> f/0.sh; echo '. ./lib.sh; f{n}' > t/{n}.sh; git add -A; git commit -qm f{n}"));
                }
                done("done")
            });
            (n, w)
        })
        .collect();
    let s = go_on(&set, &crew(work, vec![]), Arc::default());
    assert_eq!(landed(&s), [1, 2, 3, 4, 5, 6], "{:?}", s.items);
    assert!(s.items.values().any(|i| i.sent_back.iter().any(|(at, _)| at == "conflict")));
    for n in 1..=6 {
        assert_eq!(sh(&set.repo, &format!("git show night/n1:f/0.sh | grep -c '^f{n}()'")), "1");
    }
}

// spec: night-shift.AC-019
#[test]
fn a_later_change_that_breaks_a_landed_feature_no_test_covers_is_taken_out() {
    let set = repo();
    let mut list = items(3);
    list[1].after = vec![1];
    list[2].after = vec![2];
    begin(&set, list, settings());
    // 1's own test does not notice when 2 breaks it; its probe does.
    let one: Box<Work> = Box::new(|dir, _, _| {
        sh(dir, "echo 'f1() { return 0; }' > f/1.sh; echo ':' > t/1.sh; git add -A; git commit -qm one");
        done("done")
    });
    let two: Box<Work> = Box::new(|dir, _, _| {
        sh(dir, "echo 'f2() { return 0; }; f1() { return 1; }' > f/2.sh; echo '. ./lib.sh; f2' > t/2.sh; git add -A; git commit -qm two");
        done("done")
    });
    let s = go_on(&set, &crew(vec![(1, one), (2, two), (3, adds(3))], vec![]), Arc::default());
    assert!(matches!(&s.items[&2].stage, Stage::Aside(Aside::TakenOut(why)) if why.contains("item 1")), "{:?}", s.items[&2].stage);
    assert!(landed(&s).contains(&1));
    assert_eq!(sh(&set.repo, "git ls-tree --name-only night/n1 f/ | grep -c 2.sh || true"), "0");
    let (run, probes) = s.closed.expect("closed");
    assert!(run.green, "{run:?}");
    assert!(probes.iter().any(|(n, p)| *n == 1 && p.after));
}

// spec: night-shift.AC-003
#[test]
fn an_item_starts_only_on_a_tree_that_has_what_it_comes_after() {
    let set = repo();
    let mut list = items(3);
    list[0].after = vec![3];
    list[1].after = vec![1];
    begin(&set, list, settings());
    let on = |n: u32, needs: u32| -> (u32, Box<Work>) {
        let add = adds(n);
        (n, Box::new(move |dir: &Path, nth, p: &str| {
            assert!(dir.join(format!("f/{needs}.sh")).exists(), "{n} began without {needs}");
            add(dir, nth, p)
        }))
    };
    let s = go_on(&set, &crew(vec![on(1, 3), on(2, 1), (3, adds(3))], vec![]), Arc::default());
    assert_eq!(landed(&s), [1, 2, 3]);
}

#[test]
fn what_cannot_be_done_is_set_aside_with_what_waits_for_it() {
    let set = repo();
    let mut list = items(4);
    list[1].after = vec![1];
    begin(&set, list, Settings { attempts: 2, ..settings() });
    let refuses: Box<Work> = Box::new(|_, _, _| TurnEnd { outcome: Outcome::NotDone("no such service".into()), ..done("") });
    let nothing: Box<Work> = Box::new(|_, _, _| done("all done!"));
    let s = go_on(&set, &crew(vec![(1, refuses), (2, adds(2)), (3, nothing), (4, adds(4))], vec![]), Arc::default());
    assert_eq!(landed(&s), [4]);
    assert_eq!(s.items[&1].stage, Stage::Aside(Aside::Refused("no such service".into())));
    assert_eq!(s.items[&2].stage, Stage::Aside(Aside::Blocked(1)));
    assert!(matches!(&s.items[&3].stage, Stage::Aside(Aside::Attempts(w)) if w.contains("commit")));
    assert!(s.closed.is_some());
}

// spec: night-shift.AC-022
#[test]
fn a_night_stopped_at_any_moment_goes_on_and_lands_nothing_twice() {
    let set = repo();
    begin(&set, items(8), Settings { workers: 4, ..settings() });
    let slow = |n: u32| -> (u32, Box<Work>) {
        let add = adds(n);
        (n, Box::new(move |dir: &Path, nth, p: &str| {
            std::thread::sleep(Duration::from_millis(150));
            if dir.join(format!("f/{n}.sh")).exists() { done("was done") } else { add(dir, nth, p) }
        }))
    };
    let crew = crew((1..=8).map(slow).collect(), vec![]);
    for _ in 0..6 {
        let stop: Arc<Stop> = Arc::default();
        let s2 = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            s2.set();
        });
        go_on(&set, &crew, stop);
        t.join().expect("timer");
    }
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), (1..=8).collect::<Vec<_>>(), "{:?}", s.items);
    assert_eq!(sh(&set.repo, "git log --merges --format=%s night/n1 | sort | uniq -d"), "");
    assert_eq!(sh(&set.repo, "git log --merges --format=%s night/n1 | wc -l"), "8");
    assert!(s.closed.expect("closed").0.green);
}

// spec: night-shift.AC-023
#[test]
fn a_usage_limit_pauses_and_costs_no_try() {
    let set = repo();
    begin(&set, items(1), Settings { attempts: 1, ..settings() });
    let add = adds(1);
    let limited: Box<Work> = Box::new(move |dir, nth, p| {
        if nth == 1 {
            let soon = journal::now_ms() / 1000 + 2;
            return TurnEnd { outcome: Outcome::Limit(Some(soon)), ..done("hit your limit") };
        }
        add(dir, nth, p)
    });
    let s = go_on(&set, &crew(vec![(1, limited)], vec![]), Arc::default());
    assert_eq!(landed(&s), [1]);
    assert_eq!(s.items[&1].attempt, 0);
}

// spec: night-shift.AC-024
#[test]
fn a_cap_stops_new_work_and_lands_what_is_ready() {
    let set = repo();
    // Each turn costs 0.50: a worker's and a checker's make 1.00 an item.
    begin(&set, items(4), Settings { workers: 1, max_cost_usd: Some(1.0), ..settings() });
    let s = go_on(&set, &crew((1..=4).map(|n| (n, adds(n))).collect(), vec![]), Arc::default());
    let out: Vec<_> = s.items.values().filter(|i| matches!(&i.stage, Stage::Aside(Aside::Bounds(w)) if w.contains("cap"))).collect();
    assert!(!landed(&s).is_empty() && !out.is_empty(), "{:?}", s.items);
    assert_eq!(landed(&s).len() + out.len(), 4);
}

#[test]
fn a_panic_in_one_thread_ends_the_process_and_not_the_night() {
    let set = repo();
    begin(&set, items(3), settings());
    let add = adds(1);
    let panics: Box<Work> = Box::new(move |dir, nth, p| if nth == 1 { panic!("a bug") } else { add(dir, nth, p) });
    let crew = crew(vec![(1, panics), (2, adds(2)), (3, adds(3))], vec![]);
    let runner = Runner::Open;
    let night = Night::load(set.places.clone(), crew.clone(), Arc::new(NoJail), runner, Arc::default()).expect("load");
    assert!(night.run().expect_err("it stops").to_string().contains("a bug"));
    drop(night);
    assert_eq!(landed(&go_on(&set, &crew, Arc::default())), [1, 2, 3]);
}

#[test]
fn a_claim_the_item_does_not_make_is_dropped_by_a_second_checker() {
    let set = repo();
    begin(&set, items(1), settings());
    let add = adds(1);
    let work: Box<Work> = Box::new(move |dir, nth, p| if nth == 1 { add(dir, nth, p) } else { done("DISPUTED: the item never asks for blue") });
    let check: Box<Check> = Box::new(|_, _, prompt| {
        if prompt.contains("disagree") {
            return json!({ "ruling": "falls" });
        }
        json!({ "verdict": "block", "probes": [has(1), probe("blue", "it is blue", "echo GONE; exit 1")] })
    });
    let twice: Box<Check> = {
        let seen = AtomicUsize::new(0);
        Box::new(move |d, n, p| {
            let v = check(d, n, p);
            if v.get("ruling").is_none() && seen.fetch_add(1, Ordering::SeqCst) > 0 {
                return json!({ "verdict": "pass", "probes": [has(1)] });
            }
            v
        })
    };
    let s = go_on(&set, &crew(vec![(1, work)], vec![(1, twice)]), Arc::default());
    assert_eq!(landed(&s), [1], "{:?}", s.items);
    assert!(s.notes.iter().any(|n| n.contains("dropped the claim")), "{:?}", s.notes);
}

/// A probe that a change to the code can make useless, not only wrong, is not held against it.
#[test]
fn a_probe_that_no_longer_runs_takes_no_landed_work_out() {
    let set = repo();
    begin(&set, items(1), settings());
    let work: Box<Work> = Box::new(|dir, nth, _| {
        let to = if nth == 1 { "echo 'f1() { return 0; }' > f/1.sh; echo ':' > t/1.sh" } else { "git mv f/1.sh f/one.sh; touch whole" };
        sh(dir, &format!("{to}; git add -A; git commit -qm try{nth}"));
        done("done")
    });
    let check: Box<Check> = Box::new(|_, nth, _| {
        if nth > 1 {
            return json!({ "verdict": "pass", "probes": [has(1)] });
        }
        json!({ "verdict": "block", "probes": [probe("by_file", "f1 is there", "sh ./f/1.sh"), probe("whole", "it is whole", "test -e whole || { echo GONE; exit 1; }")] })
    });
    let crew = crew(vec![(1, work)], vec![(1, check)]);
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), [1], "{:?}", s.items);
    let told = crew.told.lock().expect("told");
    let last = &told.iter().rfind(|(_, w, _)| !w).expect("a second check").2;
    assert!(last.contains("EARLIER PROBES") && last.contains("f1 is there"), "{last}");
}

/// Two items that conflict, both checked before either lands. `also` runs in the clone of the one
/// that has to merge. Gives how often that one was checked.
fn checks_of_a_merge(also: &'static str) -> usize {
    let set = repo();
    begin(&set, items(2), settings());
    let work = (1..=2u32)
        .map(|n| {
            let w: Box<Work> = Box::new(move |dir, nth, _| {
                if nth > 1 {
                    sh(dir, "git pull -q --no-rebase origin line || { sed -i '/^[<=>]\\{7\\}/d' f/0.sh; }");
                    sh(dir, &format!("{also}; git add -A; git commit -qm merged"));
                } else {
                    sh(dir, &format!("echo 'f{n}() {{ return 0; }}' >> f/0.sh; echo '. ./lib.sh; f{n}' > t/{n}.sh; git add -A; git commit -qm f{n}"));
                }
                done("done")
            });
            (n, w)
        })
        .collect();
    let both = Arc::new(std::sync::Barrier::new(2));
    let check = (1..=2u32)
        .map(|n| {
            let both = both.clone();
            let c: Box<Check> = Box::new(move |_, nth, _| {
                if nth == 1 {
                    both.wait();
                }
                json!({ "verdict": "pass", "probes": [has(n)] })
            });
            (n, c)
        })
        .collect();
    let crew = crew(work, check);
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), [1, 2], "{:?}", s.items);
    let merged = s.items.iter().find(|(_, i)| !i.sent_back.is_empty()).expect("one had to merge");
    checks(&crew, *merged.0)
}

#[test]
fn only_a_merge_and_nothing_more_lands_on_the_check_it_had() {
    assert_eq!(checks_of_a_merge(":"), 1);
    assert_eq!(checks_of_a_merge("echo 'sneaked() { :; }' > f/new.sh"), 2);
}

#[test]
fn a_feature_that_broke_and_whose_breaker_must_stay_is_not_called_taken_out() {
    let set = repo();
    // Once item 2 was made, the suite fails without it: something else stands on it.
    let mark = set.repo.with_file_name("mark");
    let stands = format!("[ ! -e {} ] || [ -e f/2.sh ]", mark.display());
    sh(&set.repo, &format!("echo '{stands}' > t/00.sh; git add -A; git commit -qm stands"));
    let mut list = items(2);
    list[1].after = vec![1];
    begin(&set, list, settings());
    let one: Box<Work> = Box::new(|dir, _, _| {
        sh(dir, "echo 'f1() { return 0; }' > f/1.sh; echo ':' > t/1.sh; git add -A; git commit -qm one");
        done("done")
    });
    let two: Box<Work> = Box::new(move |dir, _, _| {
        sh(dir, &format!("touch {}; echo 'f2() {{ return 0; }}; f1() {{ return 1; }}' > f/2.sh; git add -A; git commit -qm two", mark.display()));
        done("done")
    });
    let s = go_on(&set, &crew(vec![(1, one), (2, two)], vec![]), Arc::default());
    assert!(matches!(&s.items[&1].stage, Stage::Aside(Aside::Broken(why)) if why.contains("item 2")), "{:?}", s.items);
    assert_eq!(landed(&s), [2]);
    let m = fleetos_night::report::morning(&s);
    assert!(m.accept.is_none() && m.set_aside[0].kind == "broken", "{m:?}");
}

// spec: night-shift.AC-018
#[test]
fn a_test_that_a_landing_repaired_may_not_break_again() {
    let set = repo();
    sh(&set.repo, "echo '. ./lib.sh; f9' > t/9.sh; git add -A; git commit -qm broken");
    let mut list = items(2);
    list[1].after = vec![1];
    begin(&set, list, settings());
    let one: Box<Work> = Box::new(|dir, _, _| {
        sh(dir, "echo 'f1() { :; }; f9() { :; }' > f/1.sh; git add -A; git commit -qm one");
        done("done")
    });
    let two: Box<Work> = Box::new(|dir, nth, _| {
        let f9 = if nth == 1 { "f9() { return 1; }" } else { ":" };
        sh(dir, &format!("echo 'f2() {{ :; }}; {f9}' > f/2.sh; git add -A; git commit -qm two{nth}"));
        done("done")
    });
    let s = go_on(&set, &crew(vec![(1, one), (2, two)], vec![]), Arc::default());
    assert_eq!(landed(&s), [1, 2], "{:?}", s.items);
    assert_eq!(s.items[&1].repaired, ["t t9"]);
    assert!(s.items[&2].sent_back.iter().any(|(at, why)| at == "suite" && why.contains("t9")), "{:?}", s.items[&2]);
}

#[test]
fn a_stop_while_the_first_suite_runs_records_nothing_of_it() {
    let set = repo();
    let suite = "sh suite.sh; sleep 30";
    begin(&set, items(1), Settings { suite: suite.into(), ..settings() });
    let stop: Arc<Stop> = Arc::default();
    let (log, s2) = (set.places.runs().join("lb/run.log"), stop.clone());
    let t = std::thread::spawn(move || {
        while !std::fs::read_to_string(&log).is_ok_and(|l| l.contains("... ok")) {
            std::thread::sleep(Duration::from_millis(20));
        }
        s2.set();
    });
    let s = go_on(&set, &crew(vec![(1, adds(1))], vec![]), stop);
    t.join().expect("timer");
    assert!(s.baseline.is_none(), "{:?}", s.baseline);
}

#[test]
fn a_limit_on_the_second_checker_costs_no_try() {
    let set = repo();
    begin(&set, items(1), Settings { attempts: 2, ..settings() });
    let add = adds(1);
    let work: Box<Work> = Box::new(move |dir, nth, p| if nth == 1 { add(dir, nth, p) } else { done("DISPUTED: the item never asks for blue") });
    let check: Box<Check> = Box::new(|_, nth, _| match nth {
        1 => json!({ "verdict": "block", "probes": [has(1), probe("blue", "it is blue", "echo GONE; exit 1")] }),
        2 => json!({ "limit": true }),
        3 => json!({ "ruling": "falls" }),
        _ => json!({ "verdict": "pass", "probes": [has(1)] }),
    });
    let s = go_on(&set, &crew(vec![(1, work)], vec![(1, check)]), Arc::default());
    assert_eq!((landed(&s), s.items[&1].attempt), (vec![1], 1), "{:?}", s.items);
}

// spec: night-shift.AC-025
#[test]
fn a_night_goes_on_while_its_branch_is_checked_out() {
    let set = repo();
    sh(&set.repo, "git checkout -q -b night/n1");
    begin(&set, items(2), settings());
    let s = go_on(&set, &crew(vec![(1, adds(1)), (2, adds(2))], vec![]), Arc::default());
    assert_eq!(landed(&s), [1, 2]);
    assert_eq!(s.notes.iter().filter(|n| n.contains("could not be moved")).count(), 1, "{:?}", s.notes);
    assert_eq!(sh(&set.repo, "git rev-parse refs/night/n1"), s.tip);
}

#[test]
fn a_suite_without_names_is_asked_again_before_a_change_is_blamed() {
    let set = repo();
    let mark = set.repo.with_file_name("mark");
    // It fails once, on the first tree that has the change.
    let suite = format!("sh suite.sh && {{ [ ! -e f/1.sh ] || [ -e {0} ] || {{ touch {0}; false; }}; }}", mark.display());
    begin(&set, items(1), Settings { attempts: 1, suite, format: SuiteFormat::Exit, ..settings() });
    let s = go_on(&set, &crew(vec![(1, adds(1))], vec![]), Arc::default());
    assert_eq!(landed(&s), [1], "{:?}", s.items);
    assert_eq!(s.flaky, ["(the whole suite)"]);
}

// spec: night-shift.AC-026
#[test]
fn nothing_lands_that_no_probe_shows_to_work() {
    let set = repo();
    begin(&set, items(3), settings());
    // Nothing it says can be run; it holds with and without the change; and no probe can exist.
    let mute: Box<Check> = Box::new(|_, _, _| json!({ "verdict": "block", "probes": [probe("mute", "it is lost", "exit 3")] }));
    let always: Box<Check> = Box::new(|_, _, _| json!({ "verdict": "pass", "probes": [probe("always", "it is true", "true")] }));
    let words: Box<Check> = Box::new(|_, _, _| json!({ "verdict": "pass", "unprobed": "only a comment changed" }));
    let crew = crew((1..=3).map(|n| (n, adds(n))).collect(), vec![(1, mute), (2, always), (3, words)]);
    let s = go_on(&set, &crew, Arc::default());
    assert_eq!(landed(&s), [3], "{:?}", s.items);
    for n in [1, 2] {
        assert!(matches!(&s.items[&n].stage, Stage::Aside(Aside::Unchecked(_))), "{:?}", s.items[&n]);
        assert_eq!(checks(&crew, n), 4);
    }
    let m = fleetos_night::report::morning(&s);
    assert_eq!(m.shipped[0].gaps, ["No hidden probe: only a comment changed"]);
}

#[test]
fn a_checker_from_before_a_restart_is_let_go_before_another_begins() {
    let set = repo();
    begin(&set, items(1), settings());
    let (mut j, s) = journal::Journal::open(&set.places.journal()).expect("journal");
    j.append(Event::Started { item: 1, tip: s.tip.clone() }).expect("append");
    j.append(Event::HandedIn { item: 1, commit: s.tip }).expect("append");
    j.append(Event::Turn { item: 1, role: Role::Checker, agent: "c1".into(), task: "t".into() }).expect("append");
    drop(j);
    let crew = crew(vec![(1, adds(1))], vec![]);
    let stop: Arc<Stop> = Arc::default();
    stop.set();
    go_on(&set, &crew, stop);
    assert_eq!(*crew.freed.lock().expect("freed"), ["c1", "r1"]);
}

// spec: night-shift.AC-027
#[test]
fn a_limit_that_outlasts_the_hour_does_not_hold_the_night_up() {
    let set = repo();
    begin(&set, items(1), Settings { until: Some(journal::now_ms() / 1000 + 15), ..settings() });
    let limited: Box<Check> = Box::new(|_, _, _| json!({ "limit": true, "for": 86_400 }));
    let s = go_on(&set, &crew(vec![(1, adds(1))], vec![(1, limited)]), Arc::default());
    assert!(matches!(&s.items[&1].stage, Stage::Aside(Aside::Bounds(why)) if why.contains("not checked")), "{:?}", s.items);
    assert!(s.closed.is_some());
}

// spec: night-shift.AC-014
#[test]
fn an_accepted_edit_is_reported_also_when_something_else_sent_the_change_back() {
    let set = repo();
    std::fs::create_dir_all(set.repo.join("tests")).expect("mkdir");
    let test = |name: &str| format!("#[test]\nfn names() {{\n    assert_eq!(name(), \"{name}\");\n}}\n");
    std::fs::write(set.repo.join("tests/name.rs"), test("old")).expect("write");
    sh(&set.repo, "git add -A; git commit -qm name");
    begin(&set, items(1), settings());
    let new = test("new");
    let work: Box<Work> = Box::new(move |dir, nth, _| {
        std::fs::write(dir.join("tests/name.rs"), &new).expect("write");
        sh(dir, &format!("[ {nth} = 1 ] || touch blue; mkdir -p f t; echo 'f1() {{ :; }}' > f/1.sh; git add -A; git commit -qm try{nth}"));
        done("done")
    });
    let check: Box<Check> = Box::new(|_, nth, prompt| {
        if nth == 1 {
            assert!(prompt.contains("- E1: \""), "{prompt}");
            let blue = probe("blue", "it is blue", "test -e blue || { echo GONE; exit 1; }");
            return json!({ "verdict": "block", "probes": [has(1), blue], "accept": [{ "label": "E1", "why": "the name is new" }] });
        }
        assert!(!prompt.contains("- E1: \""), "asked again: {prompt}");
        json!({ "verdict": "pass", "probes": [has(1)] })
    });
    let s = go_on(&set, &crew(vec![(1, work)], vec![(1, check)]), Arc::default());
    assert_eq!(landed(&s), [1], "{:?}", s.items);
    assert_eq!(s.items[&1].accepted.len(), 1);
    assert!(s.items[&1].accepted[0].contains("the name is new"));
}
