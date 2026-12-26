//! The merge line: one change after another onto one tip, each tested as the tree it becomes
//! (specs/night-shift.md R-011 to R-014).

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use crate::check::{Bench, Seen};
use crate::engine::Night;
use crate::git::Merged;
use crate::suite::{Expect, Tests, bare, complete, judge, parse};
use crate::{Aside, Change, Event, Probe, ProbeRun, Result, Stage, SuiteFormat, SuiteRun, git, other};

/// Reds in a row, each of another change, after which the line asks whether the tip itself
/// still passes: a full disk fails every change alike.
const REDS: u32 = 3;
/// Failing tests that are asked again at most: more than this is no flaky test.
const AGAIN: usize = 30;
/// What is called flaky when the suite's output names no tests.
const WHOLE: &str = "(the whole suite)";

/// The line's own memory. All of it can be made again from the journal and the repository.
#[derive(Default)]
pub struct Line {
    /// The tests that passed or were known to fail on the tip.
    inventory: BTreeSet<String>,
    reds: u32,
    /// The tip on which every landed item's probes were last run and none failed.
    verified: Option<String>,
    /// Those of them that said nothing there: item, probe and what was seen.
    void: Vec<(u32, String, String)>,
}

impl Line {
    /// The suite on the starting commit, once a night: what already failed there.
    pub fn baseline(&mut self, n: &Night) -> Result<()> {
        let kept = n.places.vault().join("inventory.json");
        if n.state().baseline.is_none() {
            let base = n.plan.base.clone();
            // What a stopped run did not come to would be taken for new when it fails later.
            let Some((mut run, tests, ended)) = self.tested(n, &base, &Expect::default(), usize::MAX)? else { return Ok(()) };
            run.known = tests.failed.iter().cloned().collect();
            run.failed.clear();
            let names = matches!(n.plan.settings.format, SuiteFormat::Cargo);
            let broken = !ended || if names { tests.passed.is_empty() } else { !run.green };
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
        self.inventory = match std::fs::read(&kept).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            Some(all) => all,
            // Lost: what runs on the tip is what must go on running.
            None => {
                let tip = n.state().tip;
                let Some((_, tests, _)) = self.tested(n, &tip, &self.expect(n, &tip), AGAIN)? else { return Ok(()) };
                tests.passed.union(&tests.failed).cloned().collect()
            }
        };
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
        let mut stacked: Vec<Change> = Vec::new();
        for (item, commit) in batch {
            let ours = stacked.last().map_or(&tip, |s| &s.merge).clone();
            let message = format!("Night {}: item {item}, {}", n.plan.id, n.item(*item).title);
            match git::merge(&repo, &ours, commit, None, &message)? {
                Merged::Clean(merge) => stacked.push(Change { item: *item, commit: commit.clone(), merge }),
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

    fn test_and_land(&mut self, n: &Night, tip: &str, stacked: &[Change]) -> Result<()> {
        let Some(top) = stacked.last() else { return Ok(()) };
        let expect = self.expect(n, &top.merge);
        let Some((mut run, tests, _)) = self.tested(n, &top.merge, &expect, AGAIN)? else { return Ok(()) };
        // Failing since before the night, and passing here: from now on it must pass, unless it
        // only does so now and then.
        let repaired: Vec<String> = expect.known.intersection(&tests.passed).cloned().collect();
        if run.green && !repaired.is_empty() {
            let again = self.again(n, &repaired)?;
            if n.stop.is_set() {
                return Ok(());
            }
            for t in repaired.into_iter().filter(|t| !steady(&again, t)) {
                run.known.push(t.clone());
                run.flaky.push(t);
            }
        }
        let items: Vec<u32> = stacked.iter().map(|s| s.item).collect();
        n.record(Event::Tested { items, run: run.clone() })?;
        if run.green {
            self.reds = 0;
            self.inventory = tests.passed.union(&tests.failed).cloned().collect();
            write_whole(&n.places.vault().join("inventory.json"), &serde_json::to_vec(&self.inventory)?)?;
            n.offer(&top.merge)?;
            // One entry: a tree with only some of them was never tested, so none may be the tip.
            n.record(Event::LandedTogether { changes: stacked.to_vec(), run })?;
            for s in stacked {
                n.crew.release(&format!("w{}", s.item));
            }
            return n.publish();
        }
        if let [one] = stacked {
            self.reds += 1;
            if self.reds >= REDS {
                if !self.tip_runs(n, tip)? {
                    return Ok(());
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
        Expect { known: n.state().known, present }
    }

    fn tree(n: &Night) -> (PathBuf, PathBuf) {
        let runs = n.places.runs();
        (runs.join("line"), runs.join("lb"))
    }

    /// The suite on `commit`, and whether it ran to its end and named all that failed.
    fn suite(&self, n: &Night, commit: &str, expect: &Expect) -> Result<(SuiteRun, Tests, bool)> {
        let (tree, build) = Self::tree(n);
        git::stand_at(&tree, &n.places.line(), commit)?;
        let set = &n.plan.settings;
        let ran = n.runner.run(&set.suite, &tree, &build, set, Duration::from_secs(set.suite_wall_s), &n.stop)?;
        let (mut run, tests) = judge(set.format, commit, &ran, &moved(expect, &parse(set.format, &ran.output)));
        run.passed = tests.passed.len();
        let ended = match set.format {
            SuiteFormat::Exit => ran.code.is_some(),
            SuiteFormat::Cargo => complete(&ran.output, ran.code, &tests.failed),
        };
        Ok((run, tests, ended))
    }

    /// The suite on `commit`, what failed asked once more if it is `most` tests or fewer. `None`:
    /// the stop was set, and what was seen says nothing.
    fn tested(&self, n: &Night, commit: &str, expect: &Expect, most: usize) -> Result<Option<(SuiteRun, Tests, bool)>> {
        let (mut run, mut tests, ended) = self.suite(n, commit, expect)?;
        if n.stop.is_set() {
            return Ok(None);
        }
        if run.green || !ended {
            return Ok(Some((run, tests, ended)));
        }
        if n.plan.settings.format == SuiteFormat::Exit {
            let (mut second, tests, ended) = self.suite(n, commit, expect)?;
            if second.green {
                second.flaky.push(WHOLE.into());
            }
            return Ok((!n.stop.is_set()).then_some((second, tests, ended)));
        }
        if !run.failed.is_empty() && run.failed.len() <= most {
            let again = self.again(n, &run.failed)?;
            if n.stop.is_set() {
                return Ok(None);
            }
            let (flaky, still): (Vec<_>, Vec<_>) = run.failed.iter().cloned().partition(|t| steady(&again, t));
            for t in &flaky {
                tests.failed.remove(t);
                tests.passed.insert(t.clone());
            }
            // Only when these failures were all that was wrong.
            let absent = moved(expect, &tests).present.iter().any(|t| !tests.passed.contains(t) && !tests.failed.contains(t));
            if still.is_empty() && !absent {
                run.green = true;
                run.tail.clear();
            }
            run.passed = tests.passed.len();
            run.failed = still;
            run.flaky = flaky;
        }
        Ok(Some((run, tests, ended)))
    }

    /// Whether the suite still gets to its end on the tip. An error when it does not: then the
    /// machine is at fault and no change is. `false`: the stop was set.
    fn tip_runs(&self, n: &Night, tip: &str) -> Result<bool> {
        let Some((run, ..)) = self.tested(n, tip, &self.expect(n, tip), AGAIN)? else { return Ok(false) };
        if !run.green && run.failed.is_empty() {
            return Err(other(format!("the suite no longer runs on the tip, which passed before; look at the machine:\n{}", run.tail)));
        }
        Ok(true)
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
        // One that leaves early may have said anything before. How the run ended is no matter:
        // not every test binary takes the names.
        if set.format == SuiteFormat::Cargo && !complete(&ran.output, Some(0), &BTreeSet::new()) {
            return Ok(Tests::default());
        }
        Ok(parse(set.format, &ran.output))
    }

    /// Run the probes of every landed item on the tip. What fails is traced to the
    /// change that broke it, and that change is taken out. With `idle`, gives way as soon as
    /// something is ready to land. Says whether it did anything.
    pub fn verify(&mut self, n: &Night, idle: bool) -> Result<bool> {
        let state = n.state();
        if self.verified.as_deref() == Some(state.tip.as_str()) {
            return Ok(false);
        }
        let Some(bench) = n.bench_now(idle) else { return Ok(false) };
        let mut void = Vec::new();
        for (item, i) in &state.items {
            if i.stage != Stage::Landed {
                continue;
            }
            for probe in n.probes_of(*item)? {
                if n.stop.is_set() || (idle && !n.ready().is_empty()) {
                    return Ok(true);
                }
                let seen = seen(&bench.bench(n), &probe, &state.tip)?;
                if n.stop.is_set() {
                    return Ok(true);
                }
                match seen {
                    Seen::Holds => continue,
                    // It may no longer build since a name changed: that is no reason to take
                    // work out, and none to call it proven.
                    Seen::Void(why) => {
                        void.push((*item, probe.name, why));
                        continue;
                    }
                    Seen::Fails(_) => {}
                }
                self.trace(n, &bench.bench(n), *item, &probe)?;
                // The tip is another now: from the start.
                return Ok(true);
            }
        }
        self.verified = Some(state.tip);
        self.void = void;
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
            if seen(bench, probe, &landed[mid].1)? == Seen::Holds { lo = mid + 1 } else { hi = mid }
        }
        let (culprit, merge) = landed[hi].clone();
        let fails_there = matches!(seen(bench, probe, &merge)?, Seen::Fails(_));
        if n.stop.is_set() {
            return Ok(());
        }
        let why = if culprit == item {
            format!("on the line as it landed, this does not hold: {}", probe.claim)
        } else {
            format!("it broke item {item}: {}", probe.claim)
        };
        let before = git::commit_of(&n.places.line(), &format!("{merge}^1"))?;
        let message = format!("Night {}: take out item {culprit}\n\n{why}", n.plan.id);
        if fails_there && let Merged::Clean(without) = git::merge(&n.places.line(), &state.tip, &before, Some(&merge), &message)? {
            // Its own tests go with it, so they are not missed, and what it repaired fails again.
            let mut expect = self.expect(n, &without);
            expect.known.extend(state.items[&culprit].repaired.iter().cloned());
            let Some((run, ..)) = self.tested(n, &without, &expect, AGAIN)? else { return Ok(()) };
            if run.green && (culprit == item || seen(bench, probe, &without)? == Seen::Holds) {
                n.offer(&without)?;
                n.record(Event::TakenOut { item: culprit, tip: without, why })?;
                return n.publish();
            }
        }
        // A machine that builds nothing would condemn every item in turn.
        if n.stop.is_set() || !self.tip_runs(n, &state.tip)? {
            return Ok(());
        }
        // Later work stands on it. The feature that is gone must not be called shipped.
        let by = if culprit == item { "it did not hold when it landed".to_owned() } else { format!("it stopped when item {culprit} landed") };
        n.record(Event::SetAside {
            item,
            why: Aside::Broken(format!("{} This does not hold; {by}, and item {culprit} could not be taken out.", probe.claim)),
        })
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
                // Seen to hold on this very tip by `verify`, which ran those that are kept.
                let kept = n.probes_of(*item)?;
                let ran = |p: &&ProbeRun| {
                    p.after && kept.iter().any(|k| k.name == p.name) && !self.void.iter().any(|(of, name, _)| of == item && *name == p.name)
                };
                probes.extend(i.probes.iter().filter(ran).map(|p| (*item, p.clone())));
            }
        }
        let expect = self.expect(n, &state.tip);
        let Some((run, ..)) = self.tested(n, &state.tip, &expect, AGAIN)? else { return Ok(()) };
        for (item, name, why) in &self.void {
            let why = why.lines().find(|l| !l.trim().is_empty()).unwrap_or("it printed nothing");
            n.record(Event::Note { text: format!("Item {item}: the probe {name} could not be used on the final commit, so it shows nothing there: {}", why.trim()) })?;
        }
        n.publish()?;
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

/// What a probe says, asked twice before the answer is no: it fails only if it did so both times.
fn seen(bench: &Bench<'_>, probe: &Probe, commit: &str) -> Result<Seen> {
    let first = bench.run(probe, commit)?;
    if first == Seen::Holds {
        return Ok(first);
    }
    let second = bench.run(probe, commit)?;
    Ok(if matches!(first, Seen::Void(_)) && second != Seen::Holds { first } else { second })
}

/// Whether `test` passed when asked again, wherever a test of that name ran.
fn steady(again: &Tests, test: &str) -> bool {
    again.passed.contains(test) && !again.failed.contains(test)
}

/// Write a file so that a crash or a power cut leaves the old one or the new one.
pub fn write_whole(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension("part");
    let mut file = std::fs::File::create(&part)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(part, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_that_passed_in_one_place_and_failed_in_another_is_not_flaky() {
        let set = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        let again = Tests { passed: set(&["t a", "t b"]), failed: set(&["t b"]) };
        assert!(steady(&again, "t a"));
        assert!(!steady(&again, "t b") && !steady(&again, "t c"));
    }
}
