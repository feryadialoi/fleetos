//! What a night is made of, as the journal stores it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One thing to do, as the owner wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Its place in the list, from 1. The merge line lands in this order among those ready.
    pub id: u32,
    pub title: String,
    /// The whole entry, title included, as given.
    pub text: String,
    /// Items that must have landed first.
    #[serde(default)]
    pub after: Vec<u32>,
}

/// What the owner chose for a night.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Items worked on at once.
    pub workers: usize,
    /// Checks going at once.
    pub checkers: usize,
    /// Warm build directories the workers share.
    pub slots: usize,
    /// Tries an item gets before it is set aside.
    pub attempts: u32,
    /// The repository's full test command.
    pub suite: String,
    /// Runs some tests again, `{tests}` being their names, to tell a flaky one from a broken
    /// one. Empty: the whole suite again.
    pub rerun: String,
    /// How to read the suite's output.
    pub format: SuiteFormat,
    /// Longest one run of the suite may take, in seconds.
    pub suite_wall_s: u64,
    /// Longest one agent turn may take, in seconds.
    pub turn_wall_s: u64,
    /// Most changes tested together by the line.
    pub batch: usize,
    /// No new work once this much is spent.
    pub max_cost_usd: Option<f64>,
    /// No new work after this, unix seconds.
    pub until: Option<i64>,
    /// A shared build directory is emptied once it is over this.
    pub slot_max_gb: u64,
    /// Variables that point a build at a directory, set to the slot in use: `CARGO_TARGET_DIR`.
    pub slot_env: Vec<String>,
    /// Commands that build, which take a slot while they run: `cargo`.
    pub slot_commands: Vec<String>,
    /// Agent kind and tier of the workers and of the checkers.
    pub worker_kind: String,
    pub worker_tier: String,
    pub checker_kind: String,
    pub checker_tier: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            workers: 100,
            checkers: 8,
            slots: 2,
            attempts: 3,
            suite: String::new(),
            rerun: String::new(),
            format: SuiteFormat::Exit,
            suite_wall_s: 1800,
            turn_wall_s: 3600,
            batch: 8,
            max_cost_usd: None,
            until: None,
            slot_max_gb: 8,
            slot_env: Vec::new(),
            slot_commands: Vec::new(),
            worker_kind: "claude".into(),
            worker_tier: "standard".into(),
            checker_kind: "claude".into(),
            checker_tier: "deep".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SuiteFormat {
    /// `cargo test` lines: `test name ... ok`.
    Cargo,
    /// Only the exit status is known.
    #[default]
    Exit,
}

/// A night as it was opened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    /// The owner's repository.
    pub repo: PathBuf,
    /// The branch the night starts from, and `accept` moves.
    pub target: String,
    /// The commit it starts from.
    pub base: String,
    pub items: Vec<Item>,
    pub settings: Settings,
}

/// The directories of a night.
#[derive(Debug, Clone)]
pub struct Places {
    pub root: PathBuf,
}

impl Places {
    pub fn new(home: &Path, id: &str) -> Places {
        Places { root: home.join("night").join(id) }
    }
    pub fn vault(&self) -> PathBuf {
        self.root.join("vault")
    }
    pub fn journal(&self) -> PathBuf {
        self.vault().join("journal.jsonl")
    }
    /// The merge line's own repository, bare: merges are made without a work tree.
    pub fn line(&self) -> PathBuf {
        self.vault().join("line")
    }
    /// Where the engine runs code that workers wrote: outside the vault, so that code can be
    /// jailed away from it, and hidden from the workers, as probes are laid there.
    pub fn runs(&self) -> PathBuf {
        self.root.join("runs")
    }
    /// The clone checker `n` works in, from 1.
    pub fn check(&self, n: usize) -> PathBuf {
        self.vault().join("check").join(n.to_string())
    }
    /// Probes kept of an item's landed change.
    pub fn probes(&self, item: u32) -> PathBuf {
        self.vault().join("probes").join(item.to_string())
    }
    pub fn mirror(&self) -> PathBuf {
        self.root.join("base.git")
    }
    pub fn work(&self, item: u32) -> PathBuf {
        self.root.join("work").join(item.to_string())
    }
    pub fn slots(&self) -> PathBuf {
        self.root.join("slots")
    }
}

/// Tokens and money of one agent turn, as its CLI reported them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Worker,
    Checker,
}

/// A hidden test: files laid over the tree, and a command that exits 0 when the behaviour holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    pub name: String,
    /// The behaviour it tests, in words the worker may be told.
    pub claim: String,
    /// Path in the repository to content. Never an existing file.
    pub files: BTreeMap<String, String>,
    pub command: String,
    /// Text its output has when it fails for the reason claimed, not for a broken build.
    #[serde(default)]
    pub fails_with: String,
}

/// A probe with what the engine saw when it ran it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRun {
    pub name: String,
    pub claim: String,
    /// On the line without the change. `None`: not run.
    pub before: Option<bool>,
    /// On the line with the change.
    pub after: bool,
}

/// The suite's result on one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuiteRun {
    pub commit: String,
    /// The command ran to its end and nothing failed that did not fail before the night.
    pub green: bool,
    pub passed: usize,
    /// Failing tests by name, those known from the start left out.
    #[serde(default)]
    pub failed: Vec<String>,
    #[serde(default)]
    pub known: Vec<String>,
    #[serde(default)]
    pub flaky: Vec<String>,
    pub seconds: u64,
    /// The end of the output when it is not green.
    #[serde(default)]
    pub tail: String,
}

/// Why an item did not ship.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aside {
    /// Used up its tries; the last reason.
    Attempts(String),
    /// Its worker said it cannot be done as asked.
    Refused(String),
    /// An item it comes after did not land.
    Blocked(u32),
    /// The cap or the hour was reached.
    Bounds(String),
    /// It had landed and was taken out again.
    TakenOut(String),
    /// No checker gave a probe that shows it works, or a verdict that could be used.
    Unchecked(String),
    /// It landed and no longer works, and what broke it could not be taken out: it is still on
    /// the line.
    Broken(String),
}

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum Event {
    Opened { plan: Plan },
    /// The suite on the starting commit.
    Baseline { run: SuiteRun },
    /// An item was given a clone made from `tip`.
    Started { item: u32, tip: String },
    /// A turn began: `agent` and `task` name it to the crew, so a restart finds it again.
    Turn { item: u32, role: Role, agent: String, task: String },
    TurnEnded { item: u32, role: Role, outcome: String, usage: Usage, seconds: u64 },
    HandedIn { item: u32, commit: String },
    /// Sent back to its worker with `why`. `attempt` counts those that used a try.
    SentBack { item: u32, stage: String, why: String, attempt: u32 },
    Checked { item: u32, commit: String, probes: Vec<ProbeRun>, notes: Vec<String>, accepted: Vec<String>,
        /// Why no probe can show it, when its checker said so and gave none.
        #[serde(default)]
        unprobed: Option<String>,
    },
    /// The line tested `items` merged together.
    Tested { items: Vec<u32>, run: SuiteRun },
    /// One change landed. Only older journals have it: the changes of a batch are tested as one
    /// tree, so they land in one entry, [`Event::LandedTogether`].
    Landed { item: u32, commit: String, merge: String, run: SuiteRun },
    /// `changes` landed, one on another; `run` is of the last one's merge, the new tip.
    LandedTogether { changes: Vec<Change>, run: SuiteRun },
    SetAside { item: u32, why: Aside },
    /// A landed change was taken out again: `tip` is the line without it.
    TakenOut { item: u32, tip: String, why: String },
    Paused { until: i64, why: String },
    Resumed,
    /// The engine started again after it stopped.
    Restarted,
    Note { text: String },
    /// The last look at the final tip.
    Closed { tip: String, run: SuiteRun, probes: Vec<(u32, ProbeRun)> },
}

/// A change on the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub item: u32,
    /// What its worker handed in.
    pub commit: String,
    pub merge: String,
}

/// A journal line with its time, unix milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at: i64,
    #[serde(flatten)]
    pub event: Event,
}

/// Where an item is.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Stage {
    #[default]
    Waiting,
    Working,
    Checking,
    /// Checked, waiting for the line.
    Ready,
    Landed,
    Aside(Aside),
}

#[derive(Debug, Clone, Default)]
pub struct ItemState {
    pub stage: Stage,
    pub attempt: u32,
    /// The commit last handed in.
    pub commit: Option<String>,
    /// The turn under way: role, agent, task.
    pub turn: Option<(Role, String, String)>,
    /// What to tell its worker next, not yet told.
    pub feedback: Option<String>,
    pub probes: Vec<ProbeRun>,
    pub notes: Vec<String>,
    pub accepted: Vec<String>,
    /// Why its checker gave no probe.
    pub unprobed: Option<String>,
    /// The commit last seen by a checker and found good.
    pub checked: Option<String>,
    /// Since then it came back for nothing but conflicts.
    pub only_conflicts: bool,
    pub merge: Option<String>,
    /// Tests that failed before the night and pass since it landed.
    pub repaired: Vec<String>,
    pub run: Option<SuiteRun>,
    pub usage: Usage,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub sent_back: Vec<(String, String)>,
}

/// A night's state: the fold of its journal.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub plan: Option<Plan>,
    pub items: BTreeMap<u32, ItemState>,
    pub baseline: Option<SuiteRun>,
    /// Tests that fail since before the night, less those a landing repaired.
    pub known: BTreeSet<String>,
    pub tip: String,
    pub spent: Usage,
    pub paused_until: Option<i64>,
    pub closed: Option<(SuiteRun, Vec<(u32, ProbeRun)>)>,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    pub flaky: Vec<String>,
    pub notes: Vec<String>,
    pub restarts: u32,
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cached_tokens += o.cached_tokens;
        if let Some(c) = o.cost_usd {
            *self.cost_usd.get_or_insert(0.0) += c;
        }
    }
}

impl State {
    pub fn fold<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> State {
        let mut s = State::default();
        for e in entries {
            s.apply(e);
        }
        s
    }

    pub fn apply(&mut self, entry: &Entry) {
        let at = entry.at;
        match &entry.event {
            Event::Opened { plan } => {
                self.items = plan.items.iter().map(|i| (i.id, ItemState::default())).collect();
                self.tip.clone_from(&plan.base);
                self.opened_at = at;
                self.plan = Some(plan.clone());
            }
            Event::Baseline { run } => {
                self.known = run.known.iter().cloned().collect();
                self.baseline = Some(run.clone());
            }
            Event::Started { item, .. } => {
                let i = self.items.entry(*item).or_default();
                i.stage = Stage::Working;
                i.started_at.get_or_insert(at);
            }
            Event::Turn { item, role, agent, task } => {
                let i = self.items.entry(*item).or_default();
                i.turn = Some((*role, agent.clone(), task.clone()));
            }
            Event::TurnEnded { item, usage, .. } => {
                let i = self.items.entry(*item).or_default();
                i.turn = None;
                i.usage.add(usage);
                self.spent.add(usage);
            }
            Event::HandedIn { item, commit } => {
                let i = self.items.entry(*item).or_default();
                i.commit = Some(commit.clone());
                i.stage = Stage::Checking;
                i.feedback = None;
            }
            Event::SentBack { item, stage, why, attempt } => {
                let i = self.items.entry(*item).or_default();
                i.stage = Stage::Working;
                i.attempt = *attempt;
                i.only_conflicts &= stage == "conflict";
                i.feedback = Some(why.clone());
                i.sent_back.push((stage.clone(), why.clone()));
            }
            Event::Checked { item, commit, probes, notes, accepted, unprobed } => {
                let i = self.items.entry(*item).or_default();
                i.stage = Stage::Ready;
                i.probes.clone_from(probes);
                i.notes.clone_from(notes);
                i.accepted.clone_from(accepted);
                i.unprobed.clone_from(unprobed);
                i.checked = Some(commit.clone());
                i.only_conflicts = true;
            }
            Event::Tested { run, .. } => self.saw_flaky(run),
            Event::Landed { item, merge, run, .. } => self.landed(at, &[(*item, merge)], run),
            Event::LandedTogether { changes, run } => {
                let merges: Vec<(u32, &String)> = changes.iter().map(|c| (c.item, &c.merge)).collect();
                self.landed(at, &merges, run);
            }
            Event::SetAside { item, why } => {
                let i = self.items.entry(*item).or_default();
                i.stage = Stage::Aside(why.clone());
                i.ended_at = Some(at);
            }
            Event::TakenOut { item, tip, why } => {
                let i = self.items.entry(*item).or_default();
                i.ended_at = Some(at);
                // Older journals say so too of a change that could not be taken out.
                if *tip == self.tip {
                    i.stage = Stage::Aside(Aside::Broken(why.clone()));
                    return;
                }
                i.stage = Stage::Aside(Aside::TakenOut(why.clone()));
                // What it had repaired is broken again.
                self.known.extend(i.repaired.iter().cloned());
                self.tip.clone_from(tip);
            }
            Event::Paused { until, .. } => self.paused_until = Some(*until),
            Event::Resumed => self.paused_until = None,
            Event::Restarted => self.restarts += 1,
            Event::Note { text } => self.notes.push(text.clone()),
            Event::Closed { tip, run, probes } => {
                self.tip.clone_from(tip);
                self.saw_flaky(run);
                self.closed = Some((run.clone(), probes.clone()));
                self.closed_at = Some(at);
            }
        }
    }

    /// Whether every item has ended, one way or the other.
    pub fn settled(&self) -> bool {
        self.items.values().all(|i| matches!(i.stage, Stage::Landed | Stage::Aside(_)))
    }

    fn landed(&mut self, at: i64, merges: &[(u32, &String)], run: &SuiteRun) {
        let known: BTreeSet<String> = run.known.iter().cloned().collect();
        let repaired: Vec<String> = self.known.difference(&known).cloned().collect();
        for (item, merge) in merges {
            let i = self.items.entry(*item).or_default();
            i.stage = Stage::Landed;
            i.merge = Some((*merge).clone());
            i.run = Some(run.clone());
            i.repaired.clone_from(&repaired);
            i.ended_at = Some(at);
            self.tip.clone_from(merge);
        }
        self.known = known;
        self.saw_flaky(run);
    }

    fn saw_flaky(&mut self, run: &SuiteRun) {
        for f in &run.flaky {
            if !self.flaky.contains(f) {
                self.flaky.push(f.clone());
            }
        }
    }
}
