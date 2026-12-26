//! A night from its first item to its report: who works on what, when (specs/night-shift.md).
//!
//! Three kinds of threads share one journal. Workers' threads take items to a commit, checkers'
//! threads take commits to a verdict, and one thread is the merge line. None keeps anything the
//! journal does not have, so a night that stops anywhere is started again by running it again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::check::{self, Bench, Question, Seen, Verdict};
use crate::crew::{Crew, Outcome, Stop, Turn, TurnEnd};
use crate::gates::{self, Lost, LostKind};
use crate::git::{Merged, git, holds as git_holds, merge_base, take};
use crate::jail::Jail;
use crate::journal::{Journal, now_ms};
use crate::line::{Line, write_whole};
use crate::suite::Runner;
use crate::{Aside, Event, Item, NightError, Places, Plan, Probe, ProbeRun, Result, Role, Settings, Stage, State, git as g, other};

/// Turns of one item that broke for no fault of its own before it is given up.
const BROKEN: u32 = 4;
/// Times one item may be sent back for a conflict: those use up no try.
const CONFLICTS: usize = 12;
/// How long to wait on a usage limit that does not say when it resets.
const LIMIT_WAIT_S: i64 = 15 * 60;

/// The jails of a night's agents, which the caller knows how to make: they depend on where each
/// CLI keeps its files.
pub trait Jails: Send + Sync {
    fn worker(&self, dir: &Path) -> Result<Jail>;
    fn checker(&self, dir: &Path) -> Result<Jail>;
}

pub struct Night {
    pub places: Places,
    pub plan: Plan,
    pub crew: Arc<dyn Crew>,
    pub runner: Runner,
    pub stop: Arc<Stop>,
    jails: Arc<dyn Jails>,
    inner: Mutex<Inner>,
    /// Something was recorded.
    news: Condvar,
    benches: Mutex<Vec<bool>>,
    /// Why the owner's repository could not be given the tip, as last noted.
    unshown: Mutex<Option<String>>,
}

struct Inner {
    journal: Journal,
    state: State,
    /// Items a thread has in hand.
    held: BTreeSet<u32>,
    /// What stopped the night, when it could not go on.
    failed: Option<NightError>,
}

/// A merge a worker made itself, to be asked what it lost for as long as its item is open.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Step {
    base: String,
    ours: String,
    theirs: String,
}

/// What the vault keeps of an item between its checks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    /// Probes that hold on the change, kept to be run again as others land.
    holding: Vec<Probe>,
    /// Probes that failed on it, run first the next time.
    failing: Vec<Probe>,
    steps: Vec<Step>,
    /// What the checker accepted, by [`Question::key`].
    accepts: BTreeMap<String, Accepted>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Accepted {
    text: String,
    why: String,
}

impl Kept {
    /// Those of `questions` that were accepted, for the owner.
    fn accepted(&self, questions: &[Question]) -> Vec<String> {
        let one = |q: &Question| self.accepts.get(&q.key).map(|a| format!("{} Accepted because: {}", a.text, a.why));
        questions.iter().filter_map(one).collect()
    }
}

/// A change before its checker.
struct Checking {
    item: u32,
    commit: String,
    tip: String,
    candidate: String,
    /// All there is to accept by name, and what of it is still open.
    questions: Vec<Question>,
    asks: Vec<Question>,
    kept: Kept,
    /// Earlier probes that hold.
    runs: Vec<ProbeRun>,
    /// Claims of earlier probes that say nothing any more.
    stale: Vec<String>,
}

/// Whether a probe was seen to fail without the change and to hold with it.
fn shown(runs: &[ProbeRun]) -> bool {
    runs.iter().any(|r| r.before == Some(false) && r.after)
}

/// Claims `n` build trees out of the night's few, and gives it back.
pub struct BenchHeld<'a> {
    night: &'a Night,
    n: usize,
}

impl BenchHeld<'_> {
    pub fn bench<'b>(&self, night: &'b Night) -> Bench<'b> {
        let dir = night.places.runs();
        Bench {
            runner: &night.runner,
            set: &night.plan.settings,
            line: night.places.line(),
            tree: dir.join(format!("bench-{}", self.n)),
            build: dir.join(format!("b{}", self.n)),
            stop: &night.stop,
        }
    }
}

impl Drop for BenchHeld<'_> {
    fn drop(&mut self) {
        self.night.benches.lock().unwrap_or_else(|p| p.into_inner())[self.n] = false;
        self.night.news.notify_all();
    }
}

/// Write the journal's first line: the night exists from here.
pub fn open(places: &Places, plan: &Plan) -> Result<()> {
    let (mut journal, state) = Journal::open(&places.journal())?;
    if state.plan.is_some() {
        return Err(other(format!("night {} is there already", plan.id)));
    }
    journal.append(Event::Opened { plan: plan.clone() })?;
    Ok(())
}

impl Night {
    /// The night whose journal is in `places`, ready to run or to go on.
    pub fn load(places: Places, crew: Arc<dyn Crew>, jails: Arc<dyn Jails>, runner: Runner, stop: Arc<Stop>) -> Result<Night> {
        let (journal, state) = Journal::open(&places.journal())?;
        let plan = state.plan.clone().ok_or_else(|| other("no such night"))?;
        let benches = Mutex::new(vec![false; plan.settings.slots.max(1)]);
        let inner = Mutex::new(Inner { journal, state, held: BTreeSet::new(), failed: None });
        Ok(Night { places, plan, crew, runner, stop, jails, inner, news: Condvar::new(), benches, unshown: Mutex::default() })
    }

    /// Run to the end. Returns early, with nothing lost, when the stop is set.
    pub fn run(&self) -> Result<()> {
        if self.state().closed.is_some() {
            return Ok(());
        }
        if self.state().baseline.is_some() || self.state().items.values().any(|i| i.stage != Stage::Waiting) {
            self.record(Event::Restarted)?;
        }
        self.prepare()?;
        // A check is begun anew, in a directory that another item's may get: no checker from
        // before may still write there.
        for (item, i) in &self.state().items {
            if matches!(i.turn, Some((Role::Checker, ..))) {
                self.crew.release(&format!("c{item}"));
                self.crew.release(&format!("r{item}"));
            }
        }
        std::thread::scope(|scope| {
            let set = &self.plan.settings;
            scope.spawn(|| {
                self.guarded(|| {
                    let mut line = Line::default();
                    line.baseline(self)?;
                    line.work(self)?;
                    if self.stop.is_set() { Ok(()) } else { line.close(self) }
                });
                // Closed, or cannot go on: the others end too.
                self.stop.set();
                self.news.notify_all();
            });
            for _ in 0..set.workers.clamp(1, self.plan.items.len().max(1)) {
                scope.spawn(|| self.guarded(|| self.workers()));
            }
            for lane in 1..=set.checkers.max(1) {
                scope.spawn(move || self.guarded(|| self.checkers(lane)));
            }
        });
        match self.lock().failed.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn state(&self) -> State {
        self.lock().state.clone()
    }

    pub fn item(&self, id: u32) -> &Item {
        // Ids are given by the plan, and only by it.
        self.plan.items.iter().find(|i| i.id == id).unwrap_or(&self.plan.items[0])
    }

    /// An error no item is to blame for ends the night's process; it can be run again.
    fn failing(&self, r: Result<()>) {
        if let Err(e) = r {
            self.lock().failed.get_or_insert(e);
            self.stop.set();
            self.news.notify_all();
        }
    }

    /// Run a thread's work. A panic ends the night's process as an error does: a thread that
    /// is gone would leave its item in hand and the rest waiting for it until morning.
    fn guarded(&self, work: impl FnOnce() -> Result<()>) {
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        self.failing(ran.unwrap_or_else(|p| {
            let why = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()));
            Err(other(format!("a thread of the night panicked: {}", why.unwrap_or_default())))
        }));
    }

    pub fn record(&self, event: Event) -> Result<()> {
        let mut inner = self.lock();
        let entry = inner.journal.append(event)?;
        inner.state.apply(&entry);
        drop(inner);
        self.news.notify_all();
        Ok(())
    }

    /// Wait for something to happen, or for `at_most`.
    pub fn wait(&self, at_most: Duration) {
        let inner = self.lock();
        if !self.stop.is_set() {
            drop(self.news.wait_timeout(inner, at_most));
        }
    }

    /// Items the line may take, in its order: first those that already had to make way.
    pub fn ready(&self) -> Vec<(u32, String)> {
        let inner = self.lock();
        let mut out: Vec<(bool, u32, String)> = inner
            .state
            .items
            .iter()
            .filter(|(_, i)| i.stage == Stage::Ready)
            .filter_map(|(id, i)| {
                let first_time = !i.sent_back.iter().any(|(s, _)| s == "conflict");
                Some((first_time, *id, i.commit.clone()?))
            })
            .collect();
        out.sort();
        out.into_iter().map(|(_, id, c)| (id, c)).collect()
    }

    /// Make every place the night needs. Does nothing where it is already made.
    fn prepare(&self) -> Result<()> {
        let p = &self.places;
        for dir in [p.vault(), p.runs(), p.slots(), p.root.join("work"), p.vault().join("check")] {
            std::fs::create_dir_all(dir)?;
        }
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p.vault(), std::fs::Permissions::from_mode(0o700))?;
        }
        let tip = self.state().tip;
        for repo in [p.line(), p.mirror()] {
            if !repo.join("HEAD").exists() {
                std::fs::create_dir_all(&repo)?;
                git(&repo, &["init", "--quiet", "--bare", "--initial-branch=line"])?;
            }
        }
        if !git_holds(&p.line(), &["cat-file", "-e", &format!("{}^{{commit}}", self.plan.base)]) {
            take(&p.line(), &self.plan.repo, &self.plan.base, "refs/night/base")?;
        }
        if !git_holds(&p.line(), &["cat-file", "-e", &format!("{tip}^{{commit}}")]) {
            return Err(other(format!("the line's repository lost its tip {tip}")));
        }
        self.publish()
    }

    /// Give the mirror `commit` before anything says it is the tip: an item may start from it
    /// the moment it is.
    pub fn offer(&self, commit: &str) -> Result<()> {
        take(&self.places.mirror(), &self.places.line(), commit, "refs/night/next")
    }

    /// Show the tip: to the workers in the mirror, to the owner as branch `night/<id>`.
    pub fn publish(&self) -> Result<()> {
        let tip = self.state().tip;
        git(&self.places.line(), &["update-ref", "refs/heads/line", &tip])?;
        take(&self.places.mirror(), &self.places.line(), &tip, "refs/heads/line")?;
        self.show(&tip)
    }

    /// Move the owner's branch `night/<id>`. Git refuses while it is checked out somewhere, and
    /// the repository may be away: neither is a reason to stop, so it is noted and tried again
    /// at the next landing and at the end.
    fn show(&self, tip: &str) -> Result<()> {
        let (repo, line, id) = (&self.plan.repo, self.places.line(), &self.plan.id);
        let Err(e) = take(repo, &line, tip, &format!("refs/heads/night/{id}")) else {
            if self.unshown.lock().unwrap_or_else(|p| p.into_inner()).take().is_some() {
                self.record(Event::Note { text: format!("The branch night/{id} is at the line's tip again.") })?;
            }
            return Ok(());
        };
        // `accept` needs the commits, whatever the branch says.
        let there = take(repo, &line, tip, &format!("refs/night/{id}")).is_ok();
        // Without the command, which names another commit each time.
        let why = match e {
            NightError::Git { stderr, .. } => stderr,
            e => e.to_string(),
        };
        let noted = self.unshown.lock().unwrap_or_else(|p| p.into_inner()).replace(why.clone());
        if noted.as_ref() != Some(&why) {
            let at = if there { format!("its commits are at refs/night/{id}") } else { "its commits are only in the night's own repository".into() };
            self.record(Event::Note { text: format!("The branch night/{id} could not be moved to the line's tip and is behind it; {at}: {why}") })?;
        }
        Ok(())
    }

    // ---- workers ----

    /// Whether new work may start; if not, why.
    fn bounds(&self) -> Option<String> {
        let set = &self.plan.settings;
        let spent = self.lock().state.spent.cost_usd.unwrap_or(0.0);
        if let Some(cap) = set.max_cost_usd
            && spent >= cap
        {
            return Some(format!("the cap of ${cap:.2} was reached (${spent:.2} spent)"));
        }
        if let Some(until) = set.until
            && now_ms() / 1000 >= until
        {
            return Some("the hour the night ends was reached".into());
        }
        None
    }

    /// The next item for a worker's thread: one already begun before a new one.
    fn next_item(&self) -> Result<Option<u32>> {
        let mut inner = self.lock();
        let blocked: Vec<(u32, u32)> = self
            .plan
            .items
            .iter()
            .filter(|i| inner.state.items.get(&i.id).is_some_and(|s| s.stage == Stage::Waiting))
            .filter_map(|i| {
                let gone = |d: &&u32| inner.state.items.get(d).is_some_and(|s| matches!(s.stage, Stage::Aside(_)));
                Some((i.id, *i.after.iter().find(gone)?))
            })
            .collect();
        for (item, dep) in blocked {
            let entry = inner.journal.append(Event::SetAside { item, why: Aside::Blocked(dep) })?;
            inner.state.apply(&entry);
            self.news.notify_all();
        }
        let free = |i: &&Item, stage: Stage| {
            !inner.held.contains(&i.id) && inner.state.items.get(&i.id).is_some_and(|s| s.stage == stage)
        };
        let landed = |d: &u32| inner.state.items.get(d).is_some_and(|s| s.stage == Stage::Landed);
        let found = self
            .plan
            .items
            .iter()
            .find(|i| free(i, Stage::Working))
            .or_else(|| self.plan.items.iter().find(|i| free(i, Stage::Waiting) && i.after.iter().all(landed)))
            .map(|i| i.id);
        if let Some(id) = found {
            inner.held.insert(id);
        }
        Ok(found)
    }

    fn let_go(&self, item: u32) {
        self.lock().held.remove(&item);
        self.news.notify_all();
    }

    fn workers(&self) -> Result<()> {
        while !self.stop.is_set() {
            match self.next_item()? {
                Some(item) => {
                    let done = self.work_on(item);
                    self.let_go(item);
                    done?;
                }
                None if self.state().settled() => return Ok(()),
                None => self.wait(Duration::from_secs(2)),
            }
        }
        Ok(())
    }

    /// Take `item` from where it is to a commit handed in, or to its end.
    fn work_on(&self, item: u32) -> Result<()> {
        let mut broken = 0;
        while !self.stop.is_set() {
            let i = self.state().items[&item].clone();
            if !matches!(i.stage, Stage::Waiting | Stage::Working) {
                return Ok(());
            }
            // A turn under way is waited for, whatever was reached since it began.
            let resume = i.turn.filter(|(r, ..)| *r == Role::Worker).map(|(_, a, t)| (a, t));
            if resume.is_none()
                && let Some(why) = self.bounds()
            {
                let why = if i.stage == Stage::Waiting { format!("not started: {why}") } else { format!("unfinished: {why}") };
                return self.set_aside(item, Aside::Bounds(why));
            }
            if resume.is_none() && self.paused()? {
                self.wait(Duration::from_secs(5));
                continue;
            }
            let dir = self.places.work(item);
            if i.stage == Stage::Waiting {
                let tip = self.state().tip;
                self.make_clone(&dir, item, &tip)?;
                self.record(Event::Started { item, tip })?;
                continue;
            }
            let prompt = self.worker_prompt(item, i.feedback.as_deref());
            let end = self.turn(item, Role::Worker, format!("w{item}"), dir.clone(), prompt, self.jails.worker(&dir)?, resume)?;
            match end.outcome {
                Outcome::Stopped => return Ok(()),
                Outcome::Limit(until) => self.pause(until, &end.text)?,
                Outcome::Broken(why) => {
                    broken += 1;
                    if broken >= BROKEN {
                        return self.set_aside(item, Aside::Attempts(format!("its agent broke {broken} times: {why}")));
                    }
                    self.wait(Duration::from_secs(5 << broken));
                }
                Outcome::NotDone(why) => return self.set_aside(item, Aside::Refused(why)),
                Outcome::Done => {
                    if !self.dispute(item, &end.text)? {
                        return Ok(());
                    }
                    self.hand_in(item, &dir)?;
                }
            }
        }
        Ok(())
    }

    fn make_clone(&self, dir: &Path, item: u32, tip: &str) -> Result<()> {
        if dir.exists() {
            // Left by a stop between making it and saying so: nobody worked in it.
            std::fs::remove_dir_all(dir)?;
        }
        let from = self.places.mirror().display().to_string();
        let to = dir.display().to_string();
        let branch = format!("item-{item}");
        // `--shared`: its objects are the mirror's, so a clone costs its files and no more.
        git(&self.places.root, &["clone", "--quiet", "--shared", "--no-checkout", &from, &to])?;
        git(dir, &["checkout", "--quiet", "-B", &branch, tip])?;
        git(dir, &["config", "user.name", "FleetOS night worker"])?;
        git(dir, &["config", "user.email", "night@fleetos.invalid"])?;
        Ok(())
    }

    fn worker_prompt(&self, item: u32, feedback: Option<&str>) -> String {
        let it = self.item(item);
        let suite = &self.plan.settings.suite;
        let after = match feedback {
            None => String::new(),
            Some(f) => format!(
                "\n\nYOU WORKED ON THIS BEFORE: your commits are on this branch. It came back:\n<why>\n{f}\n</why>\nPut that right, commit, and check your work again. If something said there is not what the item asks for, and you would have to make the work worse to meet it, change nothing for it and say so on a line `DISPUTED: <why>` in your final message."
            ),
        };
        format!(
            r#"You are working alone through the night on one item of a backlog. Nobody can answer a question before morning, so decide what is reasonable and write down what you decided.

THE ITEM:
<item>
{}
</item>

HOW
- You are in a clone of your own, on branch item-{item}. The main line is `origin/line`; others are landing work on it meanwhile. Read the repository's own instructions (CLAUDE.md, AGENTS.md) first.
- Do the whole item and nothing else. Keep the change small and in the style of the code around it.
- Write tests that fail without your change. Run the tests your change touches. The full suite is `{suite}`: run it at the end if it is quick; it is run again before your work lands. Builds queue for a few shared build directories, so build only what you need.
- Do not weaken, skip or delete an existing test, and do not raise a limit in one. If your change breaks a limit, meet the limit. If the item itself makes a test wrong, change that test and say which in your commit message.
- An independent checker will try to break your work before it lands. Think of what it would try.
- Commit your work with a clear message that says what changed and why. Only what is committed counts. Do not push, tag or touch any other branch or directory.
- End with a short report: what you did, what you decided, what you did not verify. If it cannot be done as asked, commit nothing and end with one line: NOT DONE: <why>.{after}"#,
            it.text
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn turn(&self, item: u32, role: Role, seat: String, dir: PathBuf, prompt: String, jail: Jail, resume: Option<(String, String)>) -> Result<TurnEnd> {
        let started = Instant::now();
        let set = &self.plan.settings;
        let left = set.until.map(|u| u64::try_from(u - now_ms() / 1000).unwrap_or(0).max(60));
        let trouble: Mutex<Option<NightError>> = Mutex::new(None);
        let begun = |agent: &str, task: &str| {
            let said = self.record(Event::Turn { item, role, agent: agent.to_owned(), task: task.to_owned() });
            if let Err(e) = said {
                *trouble.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
            }
        };
        let end = self.crew.turn(
            &Turn {
                item,
                role,
                seat,
                dir,
                prompt,
                // A checker finishes what is ready even past the hour.
                wall_s: if role == Role::Worker { left.unwrap_or(u64::MAX).min(set.turn_wall_s) } else { set.turn_wall_s },
                jail,
                env: self.build_env(role),
                resume,
                begun: &begun,
            },
            &self.stop,
        );
        if let Some(e) = trouble.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(e);
        }
        if end.outcome != Outcome::Stopped {
            let outcome = match &end.outcome {
                Outcome::Done => "done".to_owned(),
                Outcome::NotDone(w) => format!("not done: {w}"),
                Outcome::Limit(_) => "usage limit".to_owned(),
                Outcome::Broken(w) => format!("broken: {w}"),
                Outcome::Stopped => String::new(),
            };
            self.record(Event::TurnEnded { item, role, outcome, usage: end.usage, seconds: started.elapsed().as_secs() })?;
        }
        Ok(end)
    }

    /// An agent's builds go through the shims in `bin`, which wait for a build directory.
    fn build_env(&self, role: Role) -> Vec<(String, String)> {
        let bin = self.shims(role);
        let mut env = crate::suite::unsigned();
        if bin.is_dir() {
            let path = std::env::var("PATH").unwrap_or_default();
            env.push(("PATH".into(), format!("{}:{path}", bin.display())));
        }
        env
    }

    /// Where the build shims of `role` are: `fleetos night` writes them (R-006).
    pub fn shims(&self, role: Role) -> PathBuf {
        match role {
            Role::Worker => self.places.root.join("bin"),
            Role::Checker => self.places.vault().join("bin"),
        }
    }

    fn paused(&self) -> Result<bool> {
        let mut inner = self.lock();
        match inner.state.paused_until {
            Some(u) if now_ms() / 1000 < u => Ok(true),
            Some(_) => {
                // One of the threads says it.
                let entry = inner.journal.append(Event::Resumed)?;
                inner.state.apply(&entry);
                Ok(false)
            }
            None => Ok(false),
        }
    }

    /// Whether the hour the night ends has come.
    fn late(&self) -> bool {
        self.plan.settings.until.is_some_and(|u| now_ms() / 1000 >= u)
    }

    fn pause(&self, until: Option<i64>, why: &str) -> Result<()> {
        let now = now_ms() / 1000;
        let until = until.filter(|u| *u > now).unwrap_or(now + LIMIT_WAIT_S);
        if self.state().paused_until.is_none_or(|u| u < until) {
            self.record(Event::Paused { until, why: why.chars().take(300).collect() })?;
        }
        Ok(())
    }

    fn set_aside(&self, item: u32, why: Aside) -> Result<()> {
        self.crew.release(&format!("w{item}"));
        // Its work is kept where the owner can find it.
        let dir = self.places.work(item);
        if let Ok(head) = g::head_of(&dir)
            && head != self.plan.base
            && g::take_work(&self.places.line(), &dir, &head, &format!("refs/night/left/{item}")).is_ok()
        {
            let _ = take(&self.plan.repo, &self.places.line(), &head, &format!("refs/heads/night/{}-item-{item}", self.plan.id));
        }
        self.record(Event::SetAside { item, why })
    }

    /// Send `item` back to its worker, or set it aside when that was its last try.
    pub fn send_back(&self, item: u32, stage: &str, why: &str, uses_try: bool) -> Result<()> {
        let i = self.state().items[&item].clone();
        let attempt = i.attempt + u32::from(uses_try);
        let conflicts = i.sent_back.iter().filter(|(s, _)| s == "conflict").count();
        if attempt >= self.plan.settings.attempts {
            return self.set_aside(item, Aside::Attempts(why.to_owned()));
        }
        if !uses_try && conflicts >= CONFLICTS {
            return self.set_aside(item, Aside::Attempts(format!("it conflicted with the line {conflicts} times")));
        }
        self.record(Event::SentBack { item, stage: stage.to_owned(), why: why.to_owned(), attempt })
    }

    pub fn conflict(&self, item: u32, files: &[String]) -> Result<()> {
        self.send_back(
            item,
            "conflict",
            &format!(
                "Other work has landed since you began, and yours now conflicts with it in: {}.\nRun `git pull --no-rebase origin line` and settle each conflict so that the result does all that both sides do: every field, state, case and test that either side added must still be there and still work, also where git joined the two without a word. Then run the tests of both sides and commit the merge.",
                files.iter().map(|f| check::quoted(f)).collect::<Vec<_>>().join(", ")
            ),
            false,
        )
    }

    fn hand_in(&self, item: u32, dir: &Path) -> Result<()> {
        let state = self.state();
        let i = &state.items[&item];
        let head = match g::head_of(dir) {
            Ok(h) => h,
            Err(e) => return self.send_back(item, "hand-in", &format!("Your clone has no commit to take: {e}"), true),
        };
        let dirty = match g::uncommitted(dir, &head) {
            Ok(d) => d,
            Err(e) => return self.send_back(item, "hand-in", &format!("Your clone has no commit to take: {e}"), true),
        };
        if git_holds(&self.places.line(), &["merge-base", "--is-ancestor", &head, &state.tip]) {
            return self.send_back(item, "hand-in", "There is no commit of yours on the branch. Only what is committed counts: finish the item and commit it.", true);
        }
        if !dirty.is_empty() {
            let some: String = dirty.lines().take(20).collect::<Vec<_>>().join("\n");
            return self.send_back(
                item,
                "hand-in",
                &format!("These files are not committed. Commit what belongs to your work, and remove or ignore the rest:\n{some}"),
                true,
            );
        }
        let n = i.sent_back.len() + 1;
        g::take_work(&self.places.line(), dir, &head, &format!("refs/night/items/{item}/{n}"))?;
        // It merged the line into its work: remember what each side had.
        if let Some(old) = i.commit.as_deref().filter(|c| **c != head) {
            let line = self.places.line();
            let met = merge_base(&line, &head, &state.tip)?;
            if !git_holds(&line, &["merge-base", "--is-ancestor", &met, old]) {
                let mut kept = self.kept(item)?;
                kept.steps.push(Step { base: merge_base(&line, old, &met)?, ours: met, theirs: old.to_owned() });
                self.keep(item, &kept)?;
            }
        }
        // With nothing left to begin, its agent waits: it knows the work best if it comes back.
        let more = state.items.values().any(|i| i.stage == Stage::Waiting);
        if more {
            self.crew.release(&format!("w{item}"));
        }
        self.record(Event::HandedIn { item, commit: head })
    }

    fn kept_at(&self, item: u32) -> PathBuf {
        self.places.probes(item).join("kept.json")
    }

    fn kept(&self, item: u32) -> Result<Kept> {
        let at = self.kept_at(item);
        let bytes = match std::fs::read(&at) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Kept::default()),
            read => read?,
        };
        if let Ok(kept) = serde_json::from_slice(&bytes) {
            return Ok(kept);
        }
        // Without it the item is checked from the start, and a landed one is not called proven.
        std::fs::rename(&at, at.with_extension("bad"))?;
        self.record(Event::Note { text: format!("Item {item}: what was kept of its checks could not be read, so its earlier probes are lost.") })?;
        Ok(Kept::default())
    }

    fn keep(&self, item: u32, kept: &Kept) -> Result<()> {
        write_whole(&self.kept_at(item), &serde_json::to_vec(kept)?)
    }

    /// The probes that hold on a landed item's change.
    pub fn probes_of(&self, item: u32) -> Result<Vec<Probe>> {
        Ok(self.kept(item)?.holding)
    }

    /// The worker says a claim against its work is not what the item asks: a second checker
    /// decides, from the item alone. `false`: the stop was set before it had.
    fn dispute(&self, item: u32, said: &str) -> Result<bool> {
        let Some(objection) = said.lines().find_map(|l| l.trim().trim_matches(['*', '`']).strip_prefix("DISPUTED:")) else {
            return Ok(true);
        };
        let mut kept = self.kept(item)?;
        let mut standing = Vec::new();
        for probe in std::mem::take(&mut kept.failing) {
            let Some(falls) = self.referee(item, &probe.claim, objection.trim())? else { return Ok(false) };
            if falls {
                self.record(Event::Note { text: format!("Item {item}: a second checker dropped the claim \"{}\". The worker had said: {}", probe.claim, objection.trim()) })?;
            } else {
                standing.push(probe);
            }
        }
        kept.failing = standing;
        self.keep(item, &kept)?;
        Ok(true)
    }

    /// Whether a second checker says that `claim` falls. `None`: the stop was set.
    fn referee(&self, item: u32, claim: &str, objection: &str) -> Result<Option<bool>> {
        let dir = self.places.vault().join("referee").join(item.to_string());
        std::fs::create_dir_all(&dir)?;
        while !self.stop.is_set() {
            if self.paused()? {
                if self.late() {
                    return Ok(Some(false));
                }
                self.wait(Duration::from_secs(5));
                continue;
            }
            let prompt = check::referee(self.item(item), claim, objection);
            let end = self.turn(item, Role::Checker, format!("r{item}"), dir.clone(), prompt, self.jails.checker(&dir)?, None)?;
            self.crew.release(&format!("r{item}"));
            match end.outcome {
                Outcome::Stopped => return Ok(None),
                Outcome::Limit(until) => self.pause(until, &end.text)?,
                Outcome::Done => return Ok(Some(check::falls(&end.text))),
                Outcome::Broken(_) | Outcome::NotDone(_) => return Ok(Some(false)),
            }
        }
        Ok(None)
    }

    // ---- checkers ----

    fn checkers(&self, lane: usize) -> Result<()> {
        while !self.stop.is_set() {
            let found = {
                let mut inner = self.lock();
                let id = inner.state.items.iter().find(|(id, i)| i.stage == Stage::Checking && !inner.held.contains(id)).map(|(id, _)| *id);
                if let Some(id) = id {
                    inner.held.insert(id);
                }
                id
            };
            match found {
                Some(item) => {
                    let done = self.check(item, lane);
                    self.let_go(item);
                    done?;
                }
                None if self.state().settled() => return Ok(()),
                None => self.wait(Duration::from_secs(2)),
            }
        }
        Ok(())
    }

    /// A build tree of the engine's own, or none when all are taken and `idle` work can wait.
    pub fn bench_now(&self, idle: bool) -> Option<BenchHeld<'_>> {
        loop {
            {
                let mut all = self.benches.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(n) = all.iter().position(|taken| !taken) {
                    all[n] = true;
                    return Some(BenchHeld { night: self, n });
                }
            }
            if idle || self.stop.is_set() {
                return None;
            }
            self.wait(Duration::from_millis(500));
        }
    }

    fn check(&self, item: u32, lane: usize) -> Result<()> {
        let state = self.state();
        let i = &state.items[&item];
        let line = self.places.line();
        let commit = i.commit.clone().unwrap_or_default();
        let tip = state.tip.clone();
        let candidate = match g::merge(&line, &tip, &commit, None, &format!("Item {item} on the line, to be checked"))? {
            Merged::Clean(c) => c,
            Merged::Conflict(files) => return self.conflict(item, &files),
        };
        // Kept from git's cleaning up, and named so a clone can fetch it.
        git(&line, &["update-ref", &format!("refs/night/check/{item}"), &candidate])?;

        // What needs no judgement first.
        let edits = gates::test_edits(&line, &tip, &candidate)?;
        // A limit raised to get through is refused outright. An assertion that went may belong to a
        // behaviour the item changes: that one is asked of the checker, with the other edits.
        let text = &self.item(item).text;
        let loosened: Vec<String> = edits
            .iter()
            .filter(|e| check::raised_limit(e, text))
            .map(|e| format!("- {} in {}\n  was: {}\n  now: {}", check::quoted(e.test.as_deref().unwrap_or("a shared limit")), check::quoted(&e.file), check::quoted(&e.before.join(" / ")), check::quoted(&e.after.join(" / "))))
            .collect();
        if !loosened.is_empty() {
            return self.send_back(
                item,
                "tests",
                &format!("Your change makes an existing test easier to pass, which is never accepted. Put each back as it was and meet it in the code. If the item cannot be done without it, say NOT DONE and why, so the owner can decide:\n{}", loosened.join("\n")),
                true,
            );
        }
        let mut kept = self.kept(item)?;
        let mut lost: Vec<Lost> = Vec::new();
        // This merge too: one without a conflict loses features as well.
        let here = (g::merge_base(&line, &tip, &commit)?, tip.clone(), commit.clone());
        let steps = kept.steps.iter().map(|s| (s.base.clone(), s.ours.clone(), s.theirs.clone()));
        for (base, ours, theirs) in steps.chain([here]) {
            for l in gates::merge_loss(&line, &base, &ours, &theirs, &candidate)? {
                if l.what != LostKind::Line && !lost.contains(&l) {
                    lost.push(l);
                }
            }
        }
        let protected = gates::protected(&line, &tip, &candidate, text)?;
        let questions = check::questions(&edits, &lost, &protected);
        let asks: Vec<Question> = questions.iter().filter(|q| !kept.accepts.contains_key(&q.key)).cloned().collect();

        // Then what failed the last time, and what held.
        let mut runs: Vec<ProbeRun> = Vec::new();
        let mut holding: Vec<Probe> = Vec::new();
        let mut stale = Vec::new();
        {
            let Some(held) = self.bench_now(false) else { return Ok(()) };
            let bench = held.bench(self);
            let mut against = Vec::new();
            for probe in kept.failing.iter().chain(&kept.holding) {
                if holding.iter().any(|h| h.name == probe.name) {
                    continue;
                }
                let (seen, run) = bench.both(probe, &tip, &candidate)?;
                if self.stop.is_set() {
                    return Ok(());
                }
                match seen {
                    Seen::Fails(said) => against.push(check::told(probe, &said)),
                    Seen::Holds => {
                        runs.push(run);
                        holding.push(probe.clone());
                    }
                    // It says nothing of the change as it is now, so it is kept no longer: once
                    // landed, it would speak against the item.
                    Seen::Void(_) => stale.push(probe.claim.clone()),
                }
            }
            if !against.is_empty() {
                return self.blocked(item, &against);
            }
        }
        kept.failing.clear();
        kept.holding = holding;
        // Only the line had moved, it lost nothing on the way, and all that was tried still holds.
        if i.only_conflicts
            && asks.is_empty()
            && stale.is_empty()
            && (shown(&runs) || i.unprobed.is_some())
            && let Some(checked) = &i.checked
            && self.only_merged(checked, &commit, &tip)?
        {
            self.keep(item, &kept)?;
            let accepted = kept.accepted(&questions);
            return self.record(Event::Checked { item, commit, probes: runs, notes: i.notes.clone(), accepted, unprobed: i.unprobed.clone() });
        }
        self.ask_checker(lane, Checking { item, commit, tip, candidate, questions, asks, kept, runs, stale })
    }

    /// Whether `commit` is `checked` with the line merged in and nothing else: it differs from
    /// what git makes of the two only in files that git could not merge.
    fn only_merged(&self, checked: &str, commit: &str, tip: &str) -> Result<bool> {
        let line = self.places.line();
        let met = merge_base(&line, commit, tip)?;
        let (tree, by_hand) = g::merged_tree(&line, checked, &met)?;
        let changed = git(&line, &["diff", "--name-only", "--no-renames", "-z", &tree, commit])?;
        Ok(changed.split('\0').filter(|f| !f.is_empty()).all(|f| by_hand.iter().any(|b| b == f)))
    }

    fn blocked(&self, item: u32, against: &[String]) -> Result<()> {
        self.send_back(
            item,
            "check",
            &format!("An independent checker tried your change, merged with the main line, and this does not hold:\n{}\n\nFind the cause and fix it; look for the same mistake elsewhere. Add a test of your own for it.", against.join("\n")),
            true,
        )
    }

    fn ask_checker(&self, lane: usize, case: Checking) -> Result<()> {
        let Checking { item, commit, tip, candidate, questions, asks, mut kept, mut runs, stale } = case;
        let dir = self.places.check(lane);
        let seat = format!("c{item}");
        let changed = git(&self.places.line(), &["diff", "--name-only", "--no-renames", "-z", &tip, &candidate])?;
        let instructions: Vec<String> = changed.split('\0').filter(|f| check::instructs(f)).map(str::to_owned).collect();
        let mut extra = String::new();
        let mut broken = 0;
        // Verdicts that showed nothing: after two of one checker another is asked, twice too.
        let mut empty = 0;
        let (verdict, against, notes) = loop {
            if self.stop.is_set() {
                self.crew.release(&seat);
                return Ok(());
            }
            if self.paused()? {
                if self.late() {
                    self.crew.release(&seat);
                    return self.set_aside(item, Aside::Bounds("not checked: the hour the night ends was reached, and the account was out of usage until after it".into()));
                }
                self.wait(Duration::from_secs(5));
                continue;
            }
            if extra.is_empty() {
                // Nothing of the last check's: neither files nor git configuration.
                g::wipe(&dir)?;
                std::fs::create_dir_all(&dir)?;
                g::stand_at(&dir.join("tree"), &self.places.line(), &candidate)?;
            }
            let _ = std::fs::remove_file(dir.join(check::VERDICT));
            let asked = check::Case { base: &tip, candidate: &candidate, asks: &asks, instructions: &instructions, stale: &stale };
            let mut prompt = check::brief(self.item(item), &dir, &asked, &self.plan.settings);
            if !extra.is_empty() {
                prompt = format!("{extra}\n\nWhat you were asked, once more:\n\n{prompt}");
            }
            let end = self.turn(item, Role::Checker, seat.clone(), dir.clone(), prompt, self.jails.checker(&dir)?, None)?;
            let read = match end.outcome {
                Outcome::Stopped => return Ok(()),
                Outcome::Limit(until) => {
                    self.pause(until, &end.text)?;
                    continue;
                }
                Outcome::Broken(why) | Outcome::NotDone(why) => Err(why),
                Outcome::Done => check::read(&dir, &end.text).map_err(|e| e.to_string()),
            };
            let v: Verdict = match read {
                Ok(v) => v,
                Err(why) => {
                    broken += 1;
                    if broken >= BROKEN {
                        self.crew.release(&seat);
                        return self.set_aside(item, Aside::Unchecked(format!("no verdict of its checker could be used: {why}")));
                    }
                    extra = format!("Your verdict could not be used: {why}. Give it again as asked.");
                    continue;
                }
            };
            let (mut against, mut notes, mut void) = (Vec::new(), v.notes.clone(), Vec::new());
            {
                let Some(held) = self.bench_now(false) else { return Ok(()) };
                let bench = held.bench(self);
                kept.failing.clear();
                for probe in &v.probes {
                    let (seen, run) = bench.both(probe, &tip, &candidate)?;
                    if self.stop.is_set() {
                        return Ok(());
                    }
                    match seen {
                        Seen::Holds => {
                            kept.holding.retain(|p| p.name != probe.name);
                            kept.holding.push(probe.clone());
                            runs.retain(|r| r.name != run.name);
                            runs.push(run);
                        }
                        Seen::Fails(said) => {
                            against.push(check::told(probe, &said));
                            kept.failing.push(probe.clone());
                        }
                        Seen::Void(why) => void.push((probe.name.clone(), probe.claim.clone(), why)),
                    }
                }
            }
            let short = |s: &str| s.chars().take(600).collect::<String>();
            let open = |q: &&Question| !v.accept.iter().any(|a| a.label == q.label && !a.why.trim().is_empty());
            for q in asks.iter().filter(open) {
                against.push(format!("- The item does not call for this, and it may not land with it: your change {}", check::quoted(&q.text)));
            }
            // A block of which nothing could be run is neither proven nor refuted.
            let unsaid = v.verdict == "block" && !void.is_empty() && void.len() == v.probes.len();
            let excused = v.verdict == "pass" && v.probes.is_empty() && !v.unprobed.trim().is_empty();
            if against.is_empty() && (unsaid || !(shown(&runs) || excused)) {
                empty += 1;
                let mut why: Vec<String> = void.iter().map(|(n, _, w)| format!("- {n} says nothing: {}", short(w))).collect();
                why.extend(runs.iter().filter(|r| r.before == Some(true)).map(|r| format!("- {} holds without the change as well", r.name)));
                if empty >= 4 {
                    self.crew.release(&seat);
                    return self.set_aside(item, Aside::Unchecked(format!("two checkers, asked twice each, gave no probe that shows whether it works.\n{}", why.join("\n"))));
                }
                if empty == 2 {
                    self.crew.release(&seat);
                    extra.clear();
                } else {
                    extra = format!("Your probes do not show whether the change works. Each must build and run from the root of the repository, add only new files, and print its `fails_with` when it fails; and at least one must fail without the change and hold with it.\n{}", why.join("\n"));
                }
                continue;
            }
            for (_, claim, why) in &void {
                notes.push(format!("{}{claim} ({})", crate::report::DID_NOT_HOLD, short(why).lines().next().unwrap_or("")));
            }
            if v.verdict == "block" && against.is_empty() {
                notes.push(format!("{}the checker would have blocked it, but nothing it tried failed when run: {}", crate::report::DID_NOT_HOLD, v.summary));
            }
            break (v, against, notes);
        };
        self.crew.release(&seat);
        for q in &asks {
            if let Some(a) = verdict.accept.iter().find(|a| a.label == q.label && !a.why.trim().is_empty()) {
                kept.accepts.insert(q.key.clone(), Accepted { text: q.text.clone(), why: a.why.clone() });
            }
        }
        self.keep(item, &kept)?;
        if !against.is_empty() {
            return self.blocked(item, &against);
        }
        let accepted = kept.accepted(&questions);
        let unprobed = (!shown(&runs)).then(|| verdict.unprobed.trim().to_owned());
        self.record(Event::Checked { item, commit, probes: runs, notes, accepted, unprobed })
    }
}

/// What a night would do, from the owner's words to a plan.
pub fn plan(id: &str, repo: &Path, target: &str, items: Vec<Item>, settings: Settings) -> Result<Plan> {
    if items.is_empty() {
        return Err(other("the backlog is empty"));
    }
    if settings.suite.trim().is_empty() {
        return Err(other("no test command: a night lands only what the suite passes"));
    }
    let base = g::commit_of(repo, target)?;
    Ok(Plan { id: id.to_owned(), repo: repo.to_owned(), target: target.to_owned(), base, items, settings })
}
