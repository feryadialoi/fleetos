//! The merge line: one change after another onto one tip, each tested as the tree it becomes
//! (specs/night-shift.md R-011 to R-014).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use crate::check::{Bench, Seen};
use crate::engine::Night;
use crate::git::Merged;
use crate::suite::{Expect, Tests, bare, judge, parse};
use crate::{Event, Probe, Result, Stage, SuiteFormat, SuiteRun, git, other};

/// Reds in a row, each of another change, after which the line asks whether the tip itself
/// still passes: a full disk fails every change alike.
const REDS: u32 = 3;

/// The line's own memory. All of it can be made again from the journal and the repository.
#[derive(Default)]
pub struct Line {
    /// The tests that passed or were known to fail on the tip.
    inventory: BTreeSet<String>,
    known: BTreeSet<String>,
    reds: u32,
    /// The tip on which every landed item's probes were last seen to hold.
    verified: Option<String>,
}

struct Stacked {
    item: u32,
    commit: String,
    merge: String,
}

impl Line {
    /// The suite on the starting commit, once a night: what already failed there.
    pub fn baseline(&mut self, n: &Night) -> Result<()> {
        let kept = n.places.vault().join("inventory.json");
        if n.state().baseline.is_none() {
            let base = n.plan.base.clone();
            let (mut run, mut tests) = self.suite(n, &base, &Expect::default())?;
            if n.stop.is_set() {
                // Cut short: it says nothing of the commit.
                return Ok(());
            }
            // A test that fails only sometimes is not one that fails.
            if !run.failed.is_empty() {
                let again = self.again(n, &run.failed)?;
                for t in run.failed.clone() {
                    if again.passed.contains(&t) {
                        tests.failed.remove(&t);
                        tests.passed.insert(t.clone());
                        run.flaky.push(t);
                    }
                }
            }
            run.known = tests.failed.iter().cloned().collect();
            run.failed.clear();
            let names = matches!(n.plan.settings.format, SuiteFormat::Cargo);
            let broken = if names { tests.passed.is_empty() } else { !run.green };
            if broken {
                return Err(other(format!(
                    "the suite does not run on the starting commit, so nothing could be judged by it:\n{}",
                    run.tail
                )));
            }
            run.green = run.known.is_empty();
            let all: BTreeSet<&String> = tests.passed.union(&tests.failed).collect();
            write_whole(&kept, &serde_json::to_vec(&all)?)?;
            n.record(Event::Baseline { run })?;
        }
        self.known = n.state().baseline.map(|b| b.known.into_iter().collect()).unwrap_or_default();
        self.inventory = std::fs::read(&kept).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Ok(())
    }

    /// Land what is ready until every item has ended.
    pub fn work(&mut self, n: &Night) -> Result<()> {
        loop {
            if n.stop.is_set() {
                return Ok(());
            }
            let ready = n.ready();
            if !ready.is_empty() {
                let batch: Vec<_> = ready.into_iter().take(n.plan.settings.batch.max(1)).collect();
                self.land(n, &batch)?;
            } else if n.state().settled() {
                return Ok(());
            } else if !self.verify(n, true)? {
                n.wait(Duration::from_secs(2));
            }
        }
    }

    fn land(&mut self, n: &Night, batch: &[(u32, String)]) -> Result<()> {
        let repo = n.places.line();
        let tip = n.state().tip;
        let mut stacked: Vec<Stacked> = Vec::new();
        for (item, commit) in batch {
            let ours = stacked.last().map_or(&tip, |s| &s.merge).clone();
            let message = format!("Night {}: item {item}, {}", n.plan.id, n.item(*item).title);
            match git::merge(&repo, &ours, commit, None, &message)? {
                Merged::Clean(merge) => stacked.push(Stacked { item: *item, commit: commit.clone(), merge }),
                Merged::Conflict(files) if ours == tip => n.conflict(*item, &files)?,
                // It conflicts with one landing just before it: the next round tells.
                Merged::Conflict(_) => {}
            }
        }
        if stacked.is_empty() {
            return Ok(());
        }
        self.test_and_land(n, &tip, &stacked)
    }

    fn test_and_land(&mut self, n: &Night, tip: &str, stacked: &[Stacked]) -> Result<()> {
        let Some(top) = stacked.last() else { return Ok(()) };
        let expect = self.expect(n, &top.merge);
        let (mut run, mut tests) = self.suite(n, &top.merge, &expect)?;
        if n.stop.is_set() {
            return Ok(());
        }
        if !run.green && !run.failed.is_empty() && run.failed.len() <= 30 {
            let again = self.again(n, &run.failed)?;
            let (flaky, still): (Vec<_>, Vec<_>) = run.failed.iter().cloned().partition(|t| again.passed.contains(t));
            // Only when these failures were all that was wrong.
            let absent = expect.present.iter().any(|t| !tests.passed.contains(t) && !tests.failed.contains(t));
            if still.is_empty() && !absent {
                run.green = true;
                run.tail.clear();
                for t in &flaky {
                    tests.failed.remove(t);
                    tests.passed.insert(t.clone());
                }
                run.passed = tests.passed.len();
            }
            run.failed = still;
            run.flaky = flaky;
        }
        let items: Vec<u32> = stacked.iter().map(|s| s.item).collect();
        n.record(Event::Tested { items, run: run.clone() })?;
        if run.green {
            self.reds = 0;
            self.inventory = tests.passed.union(&tests.failed).cloned().collect();
            write_whole(&n.places.vault().join("inventory.json"), &serde_json::to_vec(&self.inventory)?)?;
            n.offer(&top.merge)?;
            for s in stacked {
                n.record(Event::Landed { item: s.item, commit: s.commit.clone(), merge: s.merge.clone(), run: run.clone() })?;
                n.crew.release(&format!("w{}", s.item));
            }
            return n.publish();
        }
        if let [one] = stacked {
            self.reds += 1;
            if self.reds >= REDS {
                let (at_tip, _) = self.suite(n, tip, &self.expect(n, tip))?;
                if !at_tip.green && at_tip.failed.is_empty() {
                    return Err(other(format!("the suite no longer runs on the tip, which passed before; look at the machine:\n{}", at_tip.tail)));
                }
                self.reds = 0;
            }
            let what = if run.failed.is_empty() {
                "it does not build, or the suite did not get to its end".to_owned()
            } else {
                format!("these tests fail that passed before: {}", run.failed.join(", "))
            };
            return n.send_back(
                one.item,
                "suite",
                &format!(
                    "Merged with the current main line, your change breaks it: {what}.\nBring the main line into your branch (`git pull --no-rebase origin line`), find the cause and fix it in the code, not in the test.\n\n{}",
                    run.tail
                ),
                true,
            );
        }
        // One of several is at fault: the first half on its own, then the rest on what that left.
        let half: Vec<(u32, String)> = stacked.iter().take(stacked.len() / 2).map(|s| (s.item, s.commit.clone())).collect();
        let rest: Vec<(u32, String)> = stacked.iter().skip(stacked.len() / 2).map(|s| (s.item, s.commit.clone())).collect();
        self.land(n, &half)?;
        if n.stop.is_set() { Ok(()) } else { self.land(n, &rest) }
    }

    /// The tests that must still run on `commit`: those of the tip, less the ones whose code is
    /// gone, which the check has already judged.
    fn expect(&self, n: &Night, commit: &str) -> Expect {
        let mut present = self.inventory.clone();
        if n.plan.settings.format == SuiteFormat::Cargo && !present.is_empty() {
            let named = git::git(&n.places.line(), &["grep", "-ohE", r"fn +[A-Za-z0-9_]+", commit, "--", "*.rs"]).unwrap_or_default();
            let named: BTreeSet<&str> = named.lines().filter_map(|l| l.split_whitespace().nth(1)).collect();
            // Doc tests are named by their line, which any edit above them moves.
            present.retain(|t| !t.starts_with("doc:") && named.contains(bare(t).rsplit("::").next().unwrap_or(t)));
        }
        Expect { known: self.known.clone(), present }
    }

    fn tree(n: &Night) -> (PathBuf, PathBuf) {
        let runs = n.places.runs();
        (runs.join("line"), runs.join("lb"))
    }

    fn suite(&self, n: &Night, commit: &str, expect: &Expect) -> Result<(SuiteRun, Tests)> {
        let (tree, build) = Self::tree(n);
        git::stand_at(&tree, &n.places.line(), commit)?;
        let set = &n.plan.settings;
        let ran = n.runner.run(&set.suite, &tree, &build, set, Duration::from_secs(set.suite_wall_s), &n.stop)?;
        let (mut run, tests) = judge(set.format, commit, &ran, &moved(expect, &parse(set.format, &ran.output)));
        run.passed = tests.passed.len();
        Ok((run, tests))
    }

    /// The failed tests once more, on the tree as it stands.
    fn again(&self, n: &Night, failed: &[String]) -> Result<Tests> {
        let (tree, build) = Self::tree(n);
        let set = &n.plan.settings;
        let safe = |t: &&str| t.chars().all(|c| c.is_alphanumeric() || "_:-./".contains(c));
        let names: Vec<&str> = failed.iter().map(|t| bare(t)).filter(safe).collect();
        let command = if set.rerun.is_empty() || names.len() < failed.len() {
            set.suite.clone()
        } else {
            set.rerun.replace("{tests}", &names.join(" "))
        };
        let ran = n.runner.run(&command, &tree, &build, set, Duration::from_secs(set.suite_wall_s), &n.stop)?;
        Ok(parse(set.format, &ran.output))
    }

    /// Run the probes of every landed item on the tip. What no longer holds is traced to the
    /// change that broke it, and that change is taken out. With `idle`, gives way as soon as
    /// something is ready to land. Says whether it did anything.
    pub fn verify(&mut self, n: &Night, idle: bool) -> Result<bool> {
        let state = n.state();
        if self.verified.as_deref() == Some(state.tip.as_str()) {
            return Ok(false);
        }
        let Some(bench) = n.bench_now(idle) else { return Ok(false) };
        for (item, i) in &state.items {
            if i.stage != Stage::Landed {
                continue;
            }
            for probe in n.probes_of(*item) {
                if n.stop.is_set() || (idle && !n.ready().is_empty()) {
                    return Ok(true);
                }
                if holds(&bench.bench(n), &probe, &state.tip)? {
                    continue;
                }
                if n.stop.is_set() {
                    return Ok(true);
                }
                self.trace(n, &bench.bench(n), *item, &probe)?;
                // The tip is another now: from the start.
                return Ok(true);
            }
        }
        self.verified = Some(state.tip);
        Ok(true)
    }

    /// `probe` of the landed `item` fails on the tip: find the landing that broke it.
    fn trace(&mut self, n: &Night, bench: &Bench<'_>, item: u32, probe: &Probe) -> Result<()> {
        let state = n.state();
        let own = state.items[&item].merge.clone().unwrap_or_default();
        // The landings after its own, in the order the line has them.
        let order = git::git(&n.places.line(), &["rev-list", "--first-parent", "--reverse", &format!("{own}..{}", state.tip)])?;
        let mut landed: Vec<(u32, String)> = vec![(item, own)];
        landed.extend(order.lines().filter_map(|m| {
            let of = state.items.iter().find(|(_, i)| i.stage == Stage::Landed && i.merge.as_deref() == Some(m))?;
            Some((*of.0, m.to_owned()))
        }));
        // The first that fails, by halves: it holds before `lo`, and fails at `hi`.
        let (mut lo, mut hi) = (0, landed.len() - 1);
        while lo < hi {
            let mid = usize::midpoint(lo, hi);
            if holds(bench, probe, &landed[mid].1)? { lo = mid + 1 } else { hi = mid }
        }
        let (culprit, merge) = landed[hi].clone();
        let why = if culprit == item {
            format!("on the line as it landed, this does not hold: {}", probe.claim)
        } else {
            format!("it broke item {item}: {}", probe.claim)
        };
        let before = git::commit_of(&n.places.line(), &format!("{merge}^1"))?;
        let message = format!("Night {}: take out item {culprit}\n\n{why}", n.plan.id);
        if let Merged::Clean(without) = git::merge(&n.places.line(), &state.tip, &before, Some(&merge), &message)? {
            // Its own tests go with it, so they are not missed.
            let (run, _) = self.suite(n, &without, &self.expect(n, &without))?;
            if run.green && (culprit == item || holds(bench, probe, &without)?) {
                n.offer(&without)?;
                n.record(Event::TakenOut { item: culprit, tip: without, why })?;
                return n.publish();
            }
        }
        if n.stop.is_set() {
            return Ok(());
        }
        // Later work stands on it. The feature that is gone must not be called shipped.
        n.record(Event::Note {
            text: format!("Item {item} no longer does all it should since item {culprit} landed, and item {culprit} could not be taken out because later work builds on it. It needs you: {}", probe.claim),
        })?;
        let tip = n.state().tip;
        n.record(Event::TakenOut { item, tip, why: format!("item {culprit} broke it: {}", probe.claim) })
    }

    /// The last look: the probes, then the suite, on the final tip.
    pub fn close(&mut self, n: &Night) -> Result<()> {
        // From nothing but the commits: no file or build that code of the night left behind.
        git::wipe(&n.places.runs())?;
        self.verified = None;
        while self.verify(n, false)? {
            if n.stop.is_set() {
                return Ok(());
            }
        }
        let state = n.state();
        let mut probes = Vec::new();
        for (item, i) in &state.items {
            if i.stage == Stage::Landed {
                // Seen to hold on this very tip by `verify`.
                probes.extend(i.probes.iter().filter(|p| p.after).map(|p| (*item, p.clone())));
            }
        }
        let expect = self.expect(n, &state.tip);
        let (mut run, _) = self.suite(n, &state.tip, &expect)?;
        if !run.green && !run.failed.is_empty() {
            let again = self.again(n, &run.failed)?;
            let (flaky, still): (Vec<_>, Vec<_>) = run.failed.iter().cloned().partition(|t| again.passed.contains(t));
            run.green = still.is_empty();
            run.failed = still;
            run.flaky = flaky;
        }
        if n.stop.is_set() {
            return Ok(());
        }
        n.record(Event::Closed { tip: state.tip, run, probes })
    }
}

/// `expect` without the tests that ran under another binary or module.
fn moved(expect: &Expect, ran: &Tests) -> Expect {
    let last = |t: &str| bare(t).rsplit("::").next().unwrap_or("").to_owned();
    let seen: BTreeSet<String> = ran.passed.union(&ran.failed).map(|t| last(t)).collect();
    let here = |t: &String| ran.passed.contains(t) || ran.failed.contains(t);
    Expect {
        known: expect.known.clone(),
        present: expect.present.iter().filter(|t| here(t) || !seen.contains(&last(t))).cloned().collect(),
    }
}

/// Whether a probe holds, asked twice before the answer is no.
fn holds(bench: &Bench<'_>, probe: &Probe, commit: &str) -> Result<bool> {
    Ok(bench.run(probe, commit)? == Seen::Holds || bench.run(probe, commit)? == Seen::Holds)
}

/// Write a file so that a crash leaves the old one or the new one.
pub fn write_whole(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension("part");
    std::fs::write(&part, bytes)?;
    std::fs::rename(part, path)?;
    Ok(())
}
