//! Going back in a conversation (specs/rewind.md). Before and after each turn of a worker in a
//! git folder its files are kept. Going back puts the files this worker changed since as they
//! were, and starts a new session that gets the earlier words with the next prompt.

mod kept;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use fleetos_store::{Rewind, Turn};
use serde::Serialize;

use super::*;
use crate::server::owner::human_only;
use kept::Entry;

/// The most characters of the earlier words a new session gets.
const WORDS: usize = 20_000;

#[derive(Default)]
pub(in crate::server) struct RewindState {
    /// Held while files are put back; a prompt waits for it.
    lock: tokio::sync::Mutex<()>,
    cache: kept::Cache,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Look { task: Uuid, seq: i64 },
    Go { task: Uuid, seq: i64 },
    Undo { undo: Uuid },
}

#[derive(Deserialize)]
pub(in crate::server) struct RewindParams {
    #[serde(rename = "as")]
    caller: String,
    #[serde(flatten)]
    op: Op,
}

/// A file that going back changed: what was there, and what it was made.
#[derive(Clone, Serialize, Deserialize)]
struct Change {
    path: String,
    from: Option<Entry>,
    to: Option<Entry>,
}

#[derive(Serialize)]
struct Left {
    path: String,
    why: &'static str,
}

/// What going back to a message would do.
struct Plan {
    worker: String,
    /// The message, as it was said.
    text: String,
    /// The folder, when its files at that moment were kept.
    root: Option<PathBuf>,
    /// The kept moment gone back to.
    cut: Option<i64>,
    changes: Vec<Change>,
    left: Vec<Left>,
    /// Why no files go back, or why not all.
    why: Option<String>,
}

const SOMEBODY: &str = "somebody else changed it since";
const BESIDE: &str = "another agent worked on it at the same time";
const CUT: &str = "the turn that changed it was cut off, so it is not sure who changed it";
const LARGE: &str = "it is too large to have been kept";

fn refused(code: &str, why: impl Into<String>) -> RpcError {
    RpcError::app(code, why.into())
}

impl Daemon {
    /// The commands of a worker, by way of a task that keeps its files before a prompt goes to it,
    /// and gives the prompt the earlier words after going back. What is sent stays in order.
    pub(super) fn keeping(
        self: &Arc<Self>,
        worker: String,
        cwd: PathBuf,
        real: mpsc::UnboundedSender<Command>,
    ) -> mpsc::UnboundedSender<Command> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let d = self.clone();
        tokio::spawn(async move {
            while let Some(mut command) = rx.recv().await {
                match &mut command {
                    Command::Prompt(text) => {
                        // Not while files are put back.
                        drop(d.rewinding.lock.lock().await);
                        // First, as it forgets the moments that were gone back past.
                        let brief = d.store().take_brief(&worker);
                        d.keep_step(&worker, &cwd, "start", None).await;
                        match brief {
                            Ok(Some(brief)) => *text = format!("{brief}{text}"),
                            Ok(None) => {}
                            Err(e) => eprintln!("fleetosd: {e}"),
                        }
                    }
                    Command::Steer(text) => d.keep_step(&worker, &cwd, "steer", Some(text.clone())).await,
                    _ => {}
                }
                if real.send(command).is_err() {
                    return;
                }
            }
        });
        tx
    }

    /// Keep the files when a turn has ended, before its end is recorded.
    pub(super) async fn keep_end(&self, worker: &str, event: &Event) {
        if !matches!(event, Event::TurnEnded { .. }) {
            return;
        }
        let cwd = self.workers().get(worker).map(|w| w.info.cwd.clone());
        if let Some(cwd) = cwd {
            self.keep_step(worker, Path::new(&cwd), "end", None).await;
        }
    }

    async fn keep_step(&self, worker: &str, cwd: &Path, step: &str, words: Option<String>) {
        let Some(task) = self.workers().get(worker).and_then(|w| w.info.current_task) else { return };
        let task = task.to_string();
        // A prompt again for the same task, as a retry is: its files were kept before the first.
        if step == "start"
            && self.store().turns(worker).is_ok_and(|t| t.iter().any(|t| t.task == task && t.step == step))
        {
            return;
        }
        let Some(root) = kept::root_of(cwd).await else { return };
        let scratch = self.home.join("rewind");
        let got = kept::snapshot(&root, &scratch, &self.rewinding.cache, kept::LIMIT).await;
        let (commit, skipped, why) = match got {
            Ok(s) => {
                kept::hold(&root, worker, &task, step, &s.commit).await;
                (Some(s.commit), s.skipped, None)
            }
            Err(why) => {
                eprintln!("fleetosd: the files of {worker} were not kept: {why}");
                (None, Vec::new(), Some(why))
            }
        };
        let turn = Turn {
            worker: worker.to_owned(),
            task,
            step: step.to_owned(),
            root: root.display().to_string(),
            commit,
            skipped,
            why,
            words,
            at: fleetos_store::unix_ms(OffsetDateTime::now_utc()),
            id: 0,
        };
        if let Err(e) = self.store().add_turn(&turn) {
            eprintln!("fleetosd: {e}");
        }
    }

    /// Look at, do, or undo going back. Only the person.
    pub(in crate::server) async fn rewind(self: &Arc<Self>, p: RewindParams) -> RpcResult {
        human_only(&p.caller)?;
        // One at a time, so that pressing twice does one thing.
        let _one = self.rewinding.lock.lock().await;
        match p.op {
            Op::Look { task, seq } => {
                let (worker, _) = self.message(task, seq)?;
                self.free_to_rewind(&worker)?;
                // Gone back to this one already: what there is to undo, as a page opened again asks.
                if let Some(open) = self.store().open_rewind(&worker).map_err(store_err)?.filter(|o| o.seq == seq) {
                    return Ok(json!({ "files": [], "left": [], "kept": false, "why": null, "undo": open.id }));
                }
                self.still_there(&worker, seq)?;
                let plan = self.plan_rewind(task, seq).await?;
                let files: Vec<&str> = plan.changes.iter().map(|c| c.path.as_str()).collect();
                Ok(json!({ "files": files, "left": plan.left, "kept": plan.root.is_some(), "why": plan.why }))
            }
            Op::Go { task, seq } => self.go_back(task, seq).await,
            Op::Undo { undo } => self.undo_back(undo).await,
        }
    }

    /// The worker and the words of the message of the person at `seq` of `task`.
    fn message(&self, task: Uuid, seq: i64) -> Result<(String, String), RpcError> {
        let row = self
            .store()
            .task(task)
            .map_err(store_err)?
            .ok_or_else(|| refused("unknown_task", format!("no task {task}")))?;
        let events = self.store().worker_events(&row.worker, seq, seq.saturating_add(1), 1).map_err(store_err)?;
        let event = events.first().filter(|e| e.task == Some(task) && e.data["by"] == json!(HUMAN));
        let text = event.and_then(|e| match e.kind.as_str() {
            "dispatched" => e.data["prompt"].as_str(),
            "steered" => e.data["text"].as_str(),
            _ => None,
        });
        let text = text.ok_or_else(|| refused("no_message", "That is not a message of yours to this agent."))?;
        Ok((row.worker, text.to_owned()))
    }

    /// Refuse a message that was already gone back past.
    fn still_there(&self, worker: &str, seq: i64) -> Result<(), RpcError> {
        let events = self.store().worker_events(worker, seq, i64::MAX, 5000).map_err(store_err)?;
        let mut gone = Vec::new();
        for e in events.iter().filter(|e| e.kind == "went_back") {
            if let Some(from) = e.data["from"].as_i64() {
                gone.push(from);
            } else {
                let undid = undone(&e.data);
                gone.retain(|from| !undid.contains(from));
            }
        }
        if gone.iter().any(|from| *from <= seq) {
            return Err(refused("gone_back", "You already went back past this message."));
        }
        Ok(())
    }

    /// Whether `worker` can go back now (R-004).
    fn free_to_rewind(&self, worker: &str) -> Result<(), RpcError> {
        let (cwd, others) = {
            let workers = self.workers();
            let w = workers
                .get(worker)
                .filter(|w| w.info.state != "exited" && !w.stopping)
                .ok_or_else(|| refused("unknown_worker", "This agent has ended, so it cannot go back."))?;
            let busy = w.info.current_task.is_some()
                || !w.queue.is_empty()
                || matches!(w.info.state, "busy" | "awaiting_approval");
            if busy {
                return Err(refused("agent_works", "It works now. Stop it, or wait until it is done."));
            }
            let others: Vec<(String, String)> = workers
                .iter()
                .filter(|(name, o)| name.as_str() != worker && (o.info.current_task.is_some() || o.info.state == "busy"))
                .map(|(name, o)| (name.clone(), o.info.cwd.clone()))
                .collect();
            (w.info.cwd.clone(), others)
        };
        let mine = repo_of(&cwd);
        if let Some((name, _)) = others.iter().find(|(_, cwd)| repo_of(cwd) == mine) {
            return Err(refused("folder_in_use", format!("{name} works in the same folder now. Wait until it is done.")));
        }
        Ok(())
    }

    /// The words said with `worker` up to before the event `upto`, without what was gone back;
    /// `undoing` are the messages of a going back that is being undone.
    fn words_before(&self, worker: &str, upto: i64, undoing: &[i64]) -> Result<String, RpcError> {
        let row = self.store().workers().map_err(store_err)?.into_iter().find(|w| w.name == worker);
        let since = row.map(|w| w.started_at);
        let events = self.store().worker_events(worker, 0, upto, 5000).map_err(store_err)?;
        Ok(brief(&events, since, undoing))
    }

    async fn plan_rewind(&self, task: Uuid, seq: i64) -> Result<Plan, RpcError> {
        let (worker, text) = self.message(task, seq)?;
        let mut plan = Plan { worker: worker.clone(), text: text.clone(), root: None, cut: None, changes: Vec::new(), left: Vec::new(), why: None };
        let mut turns = self.store().turns(&worker).map_err(store_err)?;
        // What an earlier going back already put back does not count again.
        if let Some(cut) = self.store().open_rewind(&worker).map_err(store_err)?.and_then(|r| r.cut) {
            turns.retain(|t| t.id < cut);
        }
        let steered = {
            let events = self.store().worker_events(&worker, seq, seq.saturating_add(1), 1).map_err(store_err)?;
            events.first().is_some_and(|e| e.kind == "steered")
        };
        let task = task.to_string();
        let at = turns.iter().position(|t| {
            t.task == task
                && if steered {
                    t.step == "steer" && t.words.as_deref().is_some_and(|w| w.starts_with(text.trim_end()))
                } else {
                    t.step == "start"
                }
        });
        let Some(at) = at else {
            let cwd = self.workers().get(&worker).map(|w| w.info.cwd.clone()).unwrap_or_default();
            plan.why = Some(match kept::root_of(Path::new(&cwd)).await {
                Some(_) => "The files at that moment were not kept, so only the conversation goes back.".into(),
                None => "This folder is not in git, so only the conversation goes back.".into(),
            });
            return Ok(plan);
        };
        let target = &turns[at];
        let Some(commit) = &target.commit else {
            let why = target.why.as_deref().unwrap_or("it was not kept");
            plan.why = Some(format!("The files at that moment were not kept ({why}), so only the conversation goes back."));
            return Ok(plan);
        };
        let root = PathBuf::from(&target.root);
        let lost = |why: String| refused("rewind_failed", format!("The kept files cannot be read: {why}"));
        let want = kept::tree(&root, commit).await.map_err(lost)?;
        let now = kept::snapshot(&root, &self.home.join("rewind"), &self.rewinding.cache, kept::LIMIT)
            .await
            .map_err(|why| refused("rewind_failed", format!("The files of now cannot be kept, so none are touched: {why}")))?;
        let have = kept::tree(&root, &now.commit).await.map_err(lost)?;

        // Each turn of this worker since, as the moment it began and the one it ended.
        let mut spans: Vec<(&Turn, Option<&Turn>)> = Vec::new();
        for t in &turns[at..] {
            let first = spans.last().is_none_or(|(from, _)| from.task != t.task);
            if first && (t.id == target.id || t.step == "start") {
                spans.push((t, None));
            } else if t.step == "end"
                && let Some(span) = spans.last_mut().filter(|(from, _)| from.task == t.task)
            {
                span.1 = Some(t);
            }
        }
        let beside = self.store().turns_beside(&target.root, &worker).map_err(store_err)?;
        // The files this worker changed: what it left in each, or why that one is not touched.
        let mut agent: BTreeMap<String, (Option<Entry>, Option<&'static str>)> = BTreeMap::new();
        let mut unkept = false;
        let mut skipped: HashSet<String> = now.skipped.iter().cloned().collect();
        for (i, (from, to)) in spans.iter().enumerate() {
            let next = spans.get(i + 1).map(|s| s.0);
            let end = to.or(next);
            let end_commit = match end {
                Some(e) => e.commit.as_deref(),
                None => Some(now.commit.as_str()),
            };
            let (Some(a), Some(b)) = (from.commit.as_deref(), end_commit) else {
                unkept = true;
                continue;
            };
            skipped.extend(from.skipped.iter().chain(end.map(|e| &e.skipped).into_iter().flatten()).cloned());
            let before = kept::tree(&root, a).await.map_err(lost)?;
            let after = kept::tree(&root, b).await.map_err(lost)?;
            let theirs = changed_beside(&root, &beside, from.at, to.map(|t| t.at), &now.commit).await;
            for path in kept::differ(&before, &after) {
                let (was, is) = (before.get(path).cloned(), after.get(path).cloned());
                let state = match agent.get(path) {
                    // Between two of its turns somebody else changed it.
                    Some((left_as, why)) => why.or((*left_as != was).then_some(SOMEBODY)),
                    None => (want.get(path).cloned() != was).then_some(SOMEBODY),
                };
                let state = state.or(theirs.contains(path).then_some(BESIDE)).or(to.is_none().then_some(CUT));
                agent.insert(path.clone(), (is, state));
            }
        }
        for (path, (left_as, why)) in agent {
            let (want, have) = (want.get(&path), have.get(&path));
            if want == have && !skipped.contains(&path) {
                continue;
            }
            let why = why
                .or(skipped.contains(&path).then_some(LARGE))
                .or((have != left_as.as_ref()).then_some(SOMEBODY));
            match why {
                Some(why) => plan.left.push(Left { path, why }),
                None => plan.changes.push(Change { from: have.cloned(), to: want.cloned(), path }),
            }
        }
        if unkept {
            plan.why = Some("The files of a turn after this were not kept, so what that one changed stays.".into());
        }
        plan.root = Some(root);
        plan.cut = Some(target.id);
        Ok(plan)
    }

    /// Put each file from what `changes` says is there to what it is to be. One that is not as
    /// said is left and named.
    async fn apply(&self, root: &Path, changes: &[Change]) -> Vec<Left> {
        let mut left = Vec::new();
        for c in changes {
            if let Err(why) = put(root, c).await {
                left.push(Left { path: c.path.clone(), why });
            }
        }
        left
    }

    async fn go_back(self: &Arc<Self>, task: Uuid, seq: i64) -> RpcResult {
        let (worker, text) = self.message(task, seq)?;
        let open = self.store().open_rewind(&worker).map_err(store_err)?;
        if let Some(open) = &open {
            let done: Done = serde_json::from_str(&open.files).unwrap_or_default();
            // Pressed twice, or stopped in the middle: finish what was begun.
            if open.seq == seq {
                let left = match &done.root {
                    Some(root) => self.apply(Path::new(root), &done.changes).await,
                    None => Vec::new(),
                };
                let files: Vec<&str> = done.changes.iter().map(|c| c.path.as_str()).collect();
                return Ok(json!({ "text": text, "undo": open.id, "files": files, "left": left }));
            }
            if seq > open.seq {
                return Err(refused("gone_back", "You went back past this message. Undo that first, or send a message."));
            }
        }
        if open.is_none() {
            self.still_there(&worker, seq)?;
        }
        self.free_to_rewind(&worker)?;
        let plan = self.plan_rewind(task, seq).await?;
        // Keeping the files of now takes a moment, in which it may have been given work.
        self.free_to_rewind(&worker)?;
        let (session, model, effort) = {
            let workers = self.workers();
            let w = workers.get(&plan.worker).ok_or_else(|| refused("unknown_worker", "This agent has ended."))?;
            (w.info.session.clone(), w.info.model.clone(), w.info.effort.clone())
        };
        // Going further back keeps what the first one would have gone back to.
        let earlier: Option<Done> = open.as_ref().and_then(|o| serde_json::from_str(&o.files).ok());
        let session = open.as_ref().map_or(session, |o| o.session.clone());
        let words = self.words_before(&worker, seq, &[])?;
        let mut done = Done { froms: vec![seq], root: plan.root.as_ref().map(|r| r.display().to_string()), changes: plan.changes.clone() };
        if let Some(earlier) = earlier {
            done.froms.extend(earlier.froms);
            done.root = done.root.or(earlier.root);
            for old in earlier.changes {
                match done.changes.iter_mut().find(|c| c.path == old.path) {
                    Some(c) => c.from = old.from,
                    None => done.changes.push(old),
                }
            }
        }
        let record = Rewind {
            id: Uuid::now_v7(),
            worker: worker.clone(),
            seq,
            session,
            cut: [plan.cut, open.as_ref().and_then(|o| o.cut)].into_iter().flatten().min(),
            files: serde_json::to_string(&done).map_err(|e| RpcError::internal(e.to_string()))?,
        };
        // A new session first: what is said meanwhile waits for it. And written down before a
        // file is touched, so that a daemon that stops here can go on or undo.
        let fresh = Again { model, effort, session: Some(String::new()) };
        let now = self.go_again(&worker, fresh)?;
        self.store().add_rewind(&record, &words).map_err(store_err)?;
        self.store().worker_no_session(&worker).map_err(store_err)?;
        self.store().mark_handled_from(&worker, seq, OffsetDateTime::now_utc()).map_err(store_err)?;
        let mut left = plan.left;
        if let Some(root) = &plan.root {
            left.extend(self.apply(root, &plan.changes).await);
        }
        let first = plan.text.lines().next().unwrap_or("").trim();
        let said = match first.char_indices().nth(80) {
            // At the end of a word, when there is one.
            Some((i, _)) => format!("{}...", first[..i].rsplit_once(' ').map_or(&first[..i], |(words, _)| words)),
            None => first.to_owned(),
        };
        let note = format!("You went back to before \"{said}\". The agent knows nothing of what came after it.");
        self.event(None, &worker, "went_back", json!({ "text": note, "from": seq }));
        if now {
            self.start_next(&worker);
        }
        let files: Vec<&str> = plan.changes.iter().map(|c| c.path.as_str()).filter(|p| !left.iter().any(|l| l.path == *p)).collect();
        Ok(json!({ "text": plan.text, "undo": record.id, "files": files, "left": left, "why": plan.why }))
    }

    async fn undo_back(self: &Arc<Self>, undo: Uuid) -> RpcResult {
        let record = self
            .store()
            .rewind_by_id(undo)
            .map_err(store_err)?
            .ok_or_else(|| refused("too_late", "This cannot be undone any more: a message was sent since, or it was undone."))?;
        let worker = record.worker.clone();
        self.free_to_rewind(&worker)?;
        let (kind, model, effort) = {
            let workers = self.workers();
            let w = workers.get(&worker).ok_or_else(|| refused("unknown_worker", "This agent has ended."))?;
            (w.info.kind, w.info.model.clone(), w.info.effort.clone())
        };
        let done: Done = serde_json::from_str(&record.files).unwrap_or_default();
        let froms = done.froms.clone();
        let back: Vec<Change> =
            done.changes.into_iter().map(|c| Change { path: c.path, from: c.to, to: c.from }).collect();
        // Its earlier session, when its program can still open it.
        let session = record.session.clone().filter(|s| kind != AgentKind::Claude || claude_transcript_exists(s));
        let words = if session.is_some() { String::new() } else { self.words_before(&worker, i64::MAX, &done.froms)? };
        let now = self.go_again(&worker, Again { model, effort, session: Some(session.clone().unwrap_or_default()) })?;
        let left = match &done.root {
            Some(root) => self.apply(Path::new(root), &back).await,
            None => Vec::new(),
        };
        self.store().end_rewind(&record, &words).map_err(store_err)?;
        match &session {
            Some(s) => self.store().worker_session(&worker, Some(s)).map_err(store_err)?,
            None => self.store().worker_no_session(&worker).map_err(store_err)?,
        }
        let why = (session.is_none())
            .then_some("Its earlier session cannot be opened again, so a new one gets the earlier words.");
        self.event(None, &worker, "went_back", json!({ "text": "Going back was undone.", "undid": froms }));
        if now {
            self.start_next(&worker);
        }
        Ok(json!({ "ok": true, "left": left, "why": why }))
    }

    /// Let go of what was kept for a worker that is forgotten.
    pub(super) fn forget_kept(&self, worker: &str) -> Result<(), RpcError> {
        let roots = self.store().forget_turns(worker).map_err(store_err)?;
        let worker = worker.to_owned();
        tokio::spawn(async move {
            for root in roots {
                kept::forget(Path::new(&root), &worker).await;
            }
        });
        Ok(())
    }
}

/// What was changed by going back, as it is written down.
#[derive(Default, Serialize, Deserialize)]
struct Done {
    /// The messages gone back to since the last one that was sent, which one undo takes back.
    #[serde(default)]
    froms: Vec<i64>,
    root: Option<String>,
    changes: Vec<Change>,
}

/// The messages an undo took back.
fn undone(data: &Value) -> Vec<i64> {
    data["undid"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect()
}

/// The folder two workers share when their files are the same ones.
fn repo_of(cwd: &str) -> PathBuf {
    let real = Path::new(cwd).canonicalize().unwrap_or_else(|_| PathBuf::from(cwd));
    real.ancestors().find(|a| a.join(".git").exists()).map_or_else(|| real.clone(), Path::to_owned)
}

/// The paths other workers changed in turns that ran between `from` and `to` (now without one).
async fn changed_beside(root: &Path, beside: &[Turn], from: i64, to: Option<i64>, now: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for start in beside.iter().filter(|t| t.step == "start") {
        let end = beside.iter().rev().find(|t| t.step == "end" && t.task == start.task && t.worker == start.worker);
        let overlaps = to.is_none_or(|to| start.at < to) && end.is_none_or(|e| e.at > from);
        if !overlaps {
            continue;
        }
        let b = end.and_then(|e| e.commit.as_deref()).unwrap_or(now);
        let Some(a) = start.commit.as_deref() else { continue };
        if let (Ok(a), Ok(b)) = (kept::tree(root, a).await, kept::tree(root, b).await) {
            out.extend
(kept::differ(&a, &b).cloned());
        }
    }
    out
}

/// Make one file what `c` says it is to be, when it is what `c` says it is.
async fn put(root: &Path, c: &Change) -> Result<(), &'static str> {
    let bytes = async |e: &Option<Entry>| match e {
        None => Ok(None),
        Some(e) => kept::blob(root, &e.oid).await.map(|b| Some((e.mode.clone(), b))),
    };
    let from = bytes(&c.from).await.map_err(|_| "what was kept of it is gone")?;
    let to = bytes(&c.to).await.map_err(|_| "what was kept of it is gone")?;
    let there = kept::read(root, &c.path).map_err(|_| "it cannot be read")?;
    if there == to {
        return Ok(());
    }
    // Looked at again right before it is written.
    if there != from {
        return Err(SOMEBODY);
    }
    kept::write(root, &c.path, to.as_ref().map(|(m, b)| (m.as_str(), b.as_slice()))).map_err(|_| "it cannot be written")
}

/// The earlier words for a new session: what was asked and answered since `since`, without what
/// was gone back, at most [`WORDS`] characters of the latest.
fn brief(events: &[fleetos_store::TaskEvent], since: Option<OffsetDateTime>, undoing: &[i64]) -> String {
    let mut said: Vec<(i64, String)> = Vec::new();
    let mut gone: Vec<(i64, i64)> = Vec::new();
    let mut last = String::new();
    for e in events.iter().filter(|e| since.is_none_or(|s| e.at >= s)) {
        let text = |k: &str| e.data[k].as_str().unwrap_or("").trim().to_owned();
        let line = match e.kind.as_str() {
            "dispatched" | "steered" => {
                let words = if e.kind == "dispatched" { text("prompt") } else { text("text") };
                let who = match text("by").as_str() {
                    HUMAN => "The person".to_owned(),
                    by => format!("A request from {by}"),
                };
                Some((who, words))
            }
            "said" | "turn_ended" => {
                let words = text("text");
                let repeated = words == last;
                last.clone_from(&words);
                (!repeated).then(|| ("You".to_owned(), words))
            }
            "went_back" => {
                if let Some(from) = e.data["from"].as_i64() {
                    gone.push((from, e.seq));
                } else {
                    let undid = undone(&e.data);
                    gone.retain(|(from, _)| !undid.contains(from));
                }
                None
            }
            _ => None,
        };
        if let Some((who, words)) = line.filter(|(_, w)| !w.is_empty()) {
            said.push((e.seq, format!("{who}: {words}")));
        }
    }
    gone.retain(|(from, _)| !undoing.contains(from));
    let mut kept: Vec<&str> = Vec::new();
    let mut room = WORDS;
    let mut cut = String::new();
    for (seq, line) in said.iter().rev() {
        if gone.iter().any(|(from, to)| seq >= from && seq < to) {
            continue;
        }
        let long = line.chars().count();
        if long <= room {
            kept.push(line);
            room -= long;
        } else {
            cut = line.chars().skip(long - room).collect();
            break;
        }
    }
    if !cut.is_empty() {
        kept.push(&cut);
    }
    if kept.is_empty() {
        return String::new();
    }
    kept.reverse();
    format!(
        "This conversation was taken back to an earlier point, and you are a new session. This is what was \
         said up to that point, for you to go on from. Do not answer it.\n\n{}\n\n---\n\
         What is asked of you now:\n\n",
        kept.join("\n\n")
    )
}
