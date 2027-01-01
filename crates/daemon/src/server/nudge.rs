//! Live nudges, DESIGN.md section 8: an agent's hooks call `nudge` at turn boundaries so a live
//! session sees its mail without polling.
//!
//! A hook names no endpoint. It sends its process ancestry, and the endpoint whose `fleetos mcp`
//! shares the nearest ancestor (the agent process) is the one it belongs to.
//!
//! Events:
//! - `busy`: a turn is starting (the user submitted a prompt). Disarms any `idle` watch, so a
//!   reply the turn waits for with `fleetos_wait` is not taken from under it, and returns the
//!   unread mail for the hook to add to the turn.
//! - `stop`: the turn is ending. Returns the unread mail now, for a hook that can keep the turn
//!   going (codex, agy).
//! - `idle`: the session is idle. Blocks until mail arrives, then returns it, for a hook that can
//!   start a turn by itself (Claude's `asyncRewake`, pi and opencode extensions). One watch per
//!   endpoint: a newer `idle` or a `busy` ends the older watch with `superseded`.
//!
//! - `active`: a model call is starting (agy's PreInvocation). Marks the session busy and
//!   takes no mail, as it fires on every call within a turn.
//!
//! Every event that returns mail marks it read: the hook puts it in front of the agent. Only
//! mail that still needs a decision is returned (DESIGN.md 8): an approval request already
//! answered is dropped, and progress from a supervised worker stays unread and comes back as
//! a count in `collapsed`, for `fleetos_inbox`.
//!
//! Pane nudges: an agent whose hooks cannot start a turn by themselves (agy runs its hooks
//! synchronously) would leave an ask unread while idle. When its `fleetos mcp` registered from a
//! Rex pane or a tmux pane, an ask to it while it is idle types one line into that pane, once
//! per idle period.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use tokio::sync::oneshot;

use super::sessions::About;
use super::*;
use crate::lineage;
use fleetos_store::{StoredMessage, Verdict};

/// Longest body of a nudged message or a supervisor mail, in characters (DESIGN.md 16.8).
pub(super) const BODY_MAX: usize = 2000;

/// `text` as it is, or cut so that what is kept and the note after it fit in `max`
/// characters. The note says how much is missing and where the whole text is.
pub(super) fn capped(text: &str, max: usize, pointer: &str) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_owned();
    }
    let note = |more: usize| format!("\n(cut, {more} more characters: {pointer})");
    // Room for the longest note this text can get.
    let keep = max.saturating_sub(note(total).chars().count());
    let kept: String = text.chars().take(keep).collect();
    format!("{kept}{}", note(total - keep))
}

/// Longest an `idle` watch blocks; a hook re-arms it at the next turn end.
pub const MAX_IDLE_S: u64 = 24 * 60 * 60;

#[derive(Default)]
pub(super) struct NudgeState {
    /// Live endpoint -> (registration order, its `fleetos mcp` ancestry).
    lineage: Mutex<HashMap<String, (u64, Vec<u32>)>>,
    order: AtomicU64,
    /// Endpoint -> the armed `idle` watch (its token, and dropping the sender ends it).
    armed: Mutex<HashMap<String, (u64, oneshot::Sender<()>)>>,
    /// Endpoint -> messages a nudge handed over cut. `fleetos_inbox` and `fleetos_wait` return
    /// them whole, once.
    kept: Mutex<HashMap<String, Vec<fleetos_store::StoredMessage>>>,
    /// Endpoint -> the terminal pane its agent runs in, for agents with no wake of their own.
    panes: Mutex<HashMap<String, Pane>>,
    /// Endpoints in a turn now (between a busy or active event and the stop that ends it).
    busy: Mutex<HashSet<String>>,
    /// Endpoints already nudged in this idle period.
    poked: Mutex<HashSet<String>>,
    /// Endpoint -> its title and turn, as its agent told them (sessions.rs).
    about: Mutex<HashMap<String, About>>,
}

/// The terminal pane an agent runs in, read from its `fleetos mcp`'s environment.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Pane {
    /// `REX_BLOCK`, with `REX_SERVER` when set.
    pub rex_block: Option<String>,
    pub rex_server: Option<String>,
    /// `TMUX_PANE`, with the server socket from `TMUX`.
    pub tmux_pane: Option<String>,
    pub tmux_socket: Option<String>,
}

/// The line typed into an idle agent's pane when an ask arrives.
pub(super) const POKE_TEXT: &str =
    "You have a FleetOS message. Call fleetos_inbox and answer it with fleetos_reply.";

/// One program run to type into a pane.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PaneCmd {
    prog: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

impl Pane {
    /// The commands that type `text` and Enter into the pane, or none when it is not known.
    pub(super) fn commands(&self, text: &str) -> Vec<PaneCmd> {
        let s = |v: &str| v.to_owned();
        if let Some(b) = &self.rex_block {
            let env = self
                .rex_server
                .iter()
                .map(|v| (s("REX_SERVER"), v.clone()))
                .collect::<Vec<_>>();
            // Text and Enter in one write: the agent sees a submitted line, not a draft.
            return vec![PaneCmd {
                prog: s("rex"),
                args: vec![s("send"), s("-b"), b.clone(), format!("{text}\r")],
                env,
            }];
        }
        if let Some(p) = &self.tmux_pane {
            let mut base = Vec::new();
            if let Some(sock) = &self.tmux_socket {
                base.extend([s("-S"), sock.clone()]);
            }
            let mut typed = base.clone();
            typed.extend([s("send-keys"), s("-t"), p.clone(), s("-l"), s(text)]);
            let mut enter = base;
            enter.extend([s("send-keys"), s("-t"), p.clone(), s("Enter")]);
            let cmd = |args| PaneCmd {
                prog: s("tmux"),
                args,
                env: Vec::new(),
            };
            return vec![cmd(typed), cmd(enter)];
        }
        Vec::new()
    }
}

/// Agents whose hooks cannot start a turn while the session is idle, so an ask needs a pane
/// nudge. Claude (`asyncRewake`), pi and opencode (their extensions) wake themselves.
pub(super) fn needs_pane_nudge(kind: AgentKind) -> bool {
    kind.agent().pane_nudge
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub(super) enum NudgeEvent {
    Busy,
    Stop,
    Idle,
    Active,
}

#[derive(Deserialize)]
pub(super) struct NudgeParams {
    /// The hook's ancestry, nearest first (crate::lineage::ancestry).
    pids: Vec<u32>,
    event: NudgeEvent,
    timeout_s: Option<u64>,
    /// The model this session is currently running, if the hook could read it.
    model: Option<String>,
    /// What the agent calls this session, if the hook could read it.
    title: Option<String>,
    /// The agent's own id of this session, if the hook was told it.
    session: Option<String>,
}



#[derive(Deserialize)]
pub(super) struct PushParams {
    #[serde(rename = "as")]
    caller: String,
    timeout_s: Option<u64>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl NudgeState {
    pub(super) fn registered(&self, name: &str, pids: Vec<u32>, pane: Option<Pane>) {
        if let Some(pane) = pane.filter(|p| !p.commands("").is_empty()) {
            lock(&self.panes).insert(name.to_owned(), pane);
        }
        if pids.is_empty() {
            return;
        }
        let n = self.order.fetch_add(1, Ordering::Relaxed);
        lock(&self.lineage).insert(name.to_owned(), (n, pids));
    }

    /// Each registered agent's pid (the parent of its `fleetos mcp`) with the endpoints under
    /// it, the latest registration first.
    pub(super) fn agents(&self) -> std::collections::HashMap<u32, Vec<String>> {
        let map = lock(&self.lineage);
        let mut eps: Vec<_> = map.iter().collect();
        eps.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
        let mut out: std::collections::HashMap<u32, Vec<String>> = std::collections::HashMap::new();
        for (name, (_, pids)) in eps {
            if let Some(agent) = pids.get(lineage::MCP_LEVEL) {
                out.entry(*agent).or_default().push(name.clone());
            }
        }
        out
    }

    /// Each registered endpoint with the processes above its `fleetos mcp`, the latest first.
    pub(super) fn chains(&self) -> Vec<(String, Vec<u32>)> {
        let map = lock(&self.lineage);
        let mut all: Vec<_> = map.iter().collect();
        all.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
        all.into_iter().map(|(name, (_, pids))| (name.clone(), pids.clone())).collect()
    }

    /// The endpoint went away: forget it and end its watch.
    pub(super) fn disconnected(&self, name: &str) {
        lock(&self.lineage).remove(name);
        lock(&self.armed).remove(name);
        lock(&self.panes).remove(name);
        lock(&self.busy).remove(name);
        lock(&self.poked).remove(name);
        lock(&self.about).remove(name);
    }

    /// Keep what is new in `got`; whether the title, the session or the turn changed.
    pub(super) fn told(&self, name: &str, got: About) -> bool {
        let mut all = lock(&self.about);
        let had = all.entry(name.to_owned()).or_default();
        let was = had.clone();
        had.title = got.title.or(had.title.take());
        had.session = got.session.or(had.session.take());
        if got.working.is_some() && got.working != had.working {
            // An agent that does not say when it was asked: the turn that was seen to end, ends now.
            let ended = || (had.working == Some(true)).then(OffsetDateTime::now_utc);
            had.since = got.since.or_else(ended);
            had.working = got.working;
        }
        (&was.title, &was.session, was.working) != (&had.title, &had.session, had.working)
    }

    pub(super) fn about(&self, name: &str) -> About {
        lock(&self.about).get(name).cloned().unwrap_or_default()
    }

    /// A hook event: a turn starts or goes on (busy, active) or ends with nothing to keep it
    /// going (stop without mail). Either way the next idle period may be nudged again.
    fn turn(&self, name: &str, busy: bool) {
        lock(&self.poked).remove(name);
        if busy {
            lock(&self.busy).insert(name.to_owned());
        } else {
            lock(&self.busy).remove(name);
        }
    }

    /// The pane to nudge for `name` now: it has one, it is idle, and it was not nudged yet in
    /// this idle period. Taking it marks the period nudged.
    pub(super) fn take_poke(&self, name: &str) -> Option<Pane> {
        let pane = lock(&self.panes).get(name).cloned()?;
        if lock(&self.busy).contains(name) || !lock(&self.poked).insert(name.to_owned()) {
            return None;
        }
        Some(pane)
    }

    /// The messages a nudge cut for `name` (on `thread`, if given), whole, taken once.
    pub(super) fn take_kept(
        &self,
        name: &str,
        thread: Option<Uuid>,
    ) -> Vec<fleetos_store::StoredMessage> {
        let mut kept = lock(&self.kept);
        let Some(list) = kept.get_mut(name) else {
            return Vec::new();
        };
        let (out, rest) = std::mem::take(list)
            .into_iter()
            .partition(|m| thread.is_none_or(|t| m.envelope.thread == t));
        if Vec::is_empty(&rest) {
            kept.remove(name);
        } else {
            *list = rest;
        }
        out
    }

    /// The first message a nudge cut for `name` (any thread), and how many stay kept.
    pub(super) fn take_first_kept(
        &self,
        name: &str,
    ) -> Option<(fleetos_store::StoredMessage, usize)> {
        let mut kept = lock(&self.kept);
        let list = kept.get_mut(name)?;
        let first = list.remove(0);
        let left = list.len();
        if left == 0 {
            kept.remove(name);
        }
        Some((first, left))
    }

    fn endpoint_for(&self, pids: &[u32]) -> Option<String> {
        let map = lock(&self.lineage);
        let mut eps: Vec<_> = map.iter().collect();
        eps.sort_by_key(|(_, (n, _))| *n);
        lineage::nearest(
            pids,
            eps.iter()
                .map(|(name, (_, c))| (name.as_str(), c.as_slice())),
        )
        .map(str::to_owned)
    }
}

impl Daemon {
    pub(super) async fn nudge(self: &Arc<Self>, p: NudgeParams) -> RpcResult {
        let Some(name) = self.nudges.endpoint_for(&p.pids) else {
            return Err(RpcError::app(
                "no_endpoint",
                "no live fleetos mcp shares this hook's agent process",
            ));
        };
        if let Some(model) = p.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            self.store()
                .set_endpoint_model(&name, model)
                .map_err(store_err)?;
        }
        let told = |working| {
            let since = Some(OffsetDateTime::now_utc());
            self.session_told(&name, About { title: p.title.clone(), session: p.session.clone(), working: Some(working), since });
        };
        if p.event == NudgeEvent::Active {
            self.nudges.turn(&name, true);
            told(true);
            return Ok(json!({ "endpoint": name, "messages": [] }));
        }
        let token = self.nudges.order.fetch_add(1, Ordering::Relaxed);
        // Any event ends the previous watch; only `idle` arms a new one.
        let cancelled = if p.event == NudgeEvent::Idle {
            let (tx, rx) = oneshot::channel();
            lock(&self.nudges.armed).insert(name.clone(), (token, tx));
            Some(rx)
        } else {
            lock(&self.nudges.armed).remove(&name);
            None
        };
        let Some(mut cancelled) = cancelled else {
            let (msgs, collapsed) = self.take_mail(&name)?;
            // A stop that hands over mail keeps the turn going.
            let on = p.event == NudgeEvent::Busy || !msgs.is_empty();
            self.nudges.turn(&name, on);
            told(on);
            return Ok(
                json!({ "endpoint": name, "messages": msgs, "collapsed": collapsed_json(&collapsed) }),
            );
        };
        told(false);

        let timeout = p.timeout_s.unwrap_or(MAX_IDLE_S).min(MAX_IDLE_S);
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // A newer event took over: leave the mail to it.
            if !matches!(
                cancelled.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ) {
                return Ok(json!({ "endpoint": name, "messages": [], "superseded": true }));
            }
            let (msgs, collapsed) = self.take_mail(&name)?;
            if !msgs.is_empty() {
                let mut armed = lock(&self.nudges.armed);
                if armed.get(&name).is_some_and(|(t, _)| *t == token) {
                    armed.remove(&name);
                }
                drop(armed);
                told(true);
                return Ok(
                    json!({ "endpoint": name, "messages": msgs, "collapsed": collapsed_json(&collapsed) }),
                );
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = &mut cancelled => {
                    return Ok(json!({ "endpoint": name, "messages": [], "superseded": true }));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let mut armed = lock(&self.nudges.armed);
                    if armed.get(&name).is_some_and(|(t, _)| *t == token) {
                        armed.remove(&name);
                    }
                    return Ok(json!({ "endpoint": name, "messages": [] }));
                }
            }
        }
    }

    /// A channel session's mail (specs/messaging.md R-007): waits, without polling, until mail
    /// that needs the caller arrives or `timeout_s` passes, and returns it marked read with its
    /// text. Its `fleetos mcp` pushes that into the session at once.
    pub(super) async fn push(self: &Arc<Self>, p: PushParams) -> RpcResult {
        self.check_caller(&self.store(), &p.caller)?;
        let timeout = p.timeout_s.unwrap_or(MAX_IDLE_S).min(MAX_IDLE_S);
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (msgs, collapsed) = self.take_mail(&p.caller)?;
            if !msgs.is_empty() {
                let values: Vec<Value> = msgs
                    .iter()
                    .filter_map(|m| serde_json::to_value(m).ok())
                    .collect();
                let collapsed = collapsed_json(&collapsed);
                let text = crate::mailtext::text(
                    &values,
                    collapsed.as_array().map(Vec::as_slice).unwrap_or(&[]),
                );
                return Ok(json!({ "messages": values, "text": text }));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return Ok(json!({ "messages": [], "text": "" }));
                }
            }
        }
    }

    /// The unread mail that needs a decision, for a hook to put in front of the agent, and the
    /// info mail left unread as `(sender, count)`. A body over [`BODY_MAX`] characters is cut
    /// there, and the whole message kept for `fleetos_inbox`.
    fn take_mail(
        self: &Arc<Self>,
        name: &str,
    ) -> Result<(Vec<StoredMessage>, Collapsed), RpcError> {
        let (mut msgs, collapsed) = self.take_filtered(name, None, true)?;
        self.took(&msgs);
        for m in &mut msgs {
            let cut = capped(&m.envelope.body.text, BODY_MAX, "fleetos_inbox");
            if cut != m.envelope.body.text {
                lock(&self.nudges.kept)
                    .entry(name.to_owned())
                    .or_default()
                    .push(m.clone());
                m.envelope.body.text = cut;
            }
        }
        Ok((msgs, collapsed))
    }

    /// Mark `name`'s stale unread mail read, leaving everything else unread.
    pub(super) fn drop_stale(self: &Arc<Self>, name: &str) -> Result<(), RpcError> {
        let snap = self.mail_snapshot();
        self.store()
            .take_unread_with(name, None, OffsetDateTime::now_utc(), |m| {
                if classify(m, name, &snap, false) == Verdict::Drop {
                    Verdict::Drop
                } else {
                    Verdict::Leave
                }
            })
            .map_err(store_err)?;
        Ok(())
    }

    /// Unread mail for `name` that still needs a decision, marked read. A stale approval
    /// request is dropped (marked read, not returned). The caller reports `took`. With `collapse`, info mail is left
    /// unread and counted per sender in the second part; without it, info is returned.
    pub(super) fn take_filtered(
        self: &Arc<Self>,
        name: &str,
        thread: Option<Uuid>,
        collapse: bool,
    ) -> Result<(Vec<StoredMessage>, Collapsed), RpcError> {
        // Read the workers before the store is locked: the decision runs under the store lock.
        let snap = self.mail_snapshot();
        let mut collapsed: Collapsed = Vec::new();
        let msgs = self
            .store()
            .take_unread_with(name, thread, OffsetDateTime::now_utc(), |m| {
                let v = classify(m, name, &snap, collapse);
                if v == Verdict::Leave
                    && let Address::Endpoint { name: from, .. } = &m.envelope.from
                {
                    match collapsed.iter_mut().find(|(f, _)| f == from) {
                        Some((_, n)) => *n += 1,
                        None => collapsed.push((from.clone(), 1)),
                    }
                }
                v
            })
            .map_err(store_err)?;
        Ok((msgs, collapsed))
    }
}

/// Info mail left unread by a nudge: sender and how many.
pub(super) type Collapsed = Vec<(String, usize)>;

fn collapsed_json(c: &Collapsed) -> Value {
    Value::Array(
        c.iter()
            .map(|(from, count)| json!({ "from": from, "count": count }))
            .collect(),
    )
}

/// What the daemon knows of its workers when mail is judged.
#[derive(Default)]
pub(super) struct MailSnapshot {
    /// Public ids of every open approval request.
    pub open: HashSet<String>,
    /// Worker name -> its supervisor.
    pub supervisors: HashMap<String, String>,
}

/// What delivery does with `m`, unread for `to` (DESIGN.md 8, 9.6). Pure.
/// - An `approval_needed` tell from a local endpoint whose request is no longer open is stale:
///   drop it.
/// - With `collapse`, info is left: a `resumed` notice, or a tell with no mail marker from a
///   worker `to` supervises.
/// - Everything else is delivered.
pub(super) fn classify(
    m: &StoredMessage,
    to: &str,
    snap: &MailSnapshot,
    collapse: bool,
) -> Verdict {
    let env = &m.envelope;
    let mail = env
        .data
        .as_ref()
        .and_then(|d| d.get("mail"))
        .and_then(|v| v.as_str());
    let Address::Endpoint { name: from, host } = &env.from else {
        return Verdict::Take;
    };
    if host.is_none()
        && mail == Some("approval_needed")
        && let Some(id) = env
            .data
            .as_ref()
            .and_then(|d| d.get("request_id"))
            .and_then(|v| v.as_str())
        && !snap.open.contains(id)
    {
        return Verdict::Drop;
    }
    let info = env.kind == MessageKind::Tell
        && (mail == Some("resumed")
            || (mail.is_none()
                && host.is_none()
                && snap.supervisors.get(from).is_some_and(|s| s == to)));
    if collapse && info {
        Verdict::Leave
    } else {
        Verdict::Take
    }
}

impl Daemon {
    /// An ask reached `name`'s inbox: when its agent cannot wake itself and sits idle in a
    /// known pane, type the nudge line there. Best effort: a failure leaves the ask unread, as
    /// it would be without the pane.
    pub(super) fn poke_pane(&self, name: &str) {
        let kind = match self.store().endpoint(name) {
            Ok(Some(ep)) if ep.live => ep.kind,
            _ => return,
        };
        if !needs_pane_nudge(kind) {
            return;
        }
        let Some(pane) = self.nudges.take_poke(name) else {
            return;
        };
        let name = name.to_owned();
        tokio::spawn(async move {
            for PaneCmd { prog, args, env } in pane.commands(POKE_TEXT) {
                let out = tokio::process::Command::new(&prog)
                    .args(&args)
                    .envs(env)
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .output();
                match tokio::time::timeout(Duration::from_secs(10), out).await {
                    Ok(Ok(o)) if o.status.success() => {}
                    Ok(Ok(o)) => {
                        eprintln!(
                            "fleetosd: nudging {name}'s pane: {prog} exited {}: {}",
                            o.status,
                            String::from_utf8_lossy(&o.stderr).trim()
                        );
                        return;
                    }
                    Ok(Err(e)) => {
                        eprintln!("fleetosd: nudging {name}'s pane: cannot run {prog}: {e}");
                        return;
                    }
                    Err(_) => {
                        eprintln!("fleetosd: nudging {name}'s pane: {prog} timed out");
                        return;
                    }
                }
            }
            eprintln!("fleetosd: nudged {name}'s pane");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(
        from: &str,
        host: Option<&str>,
        kind: MessageKind,
        data: Option<Value>,
    ) -> StoredMessage {
        let ep = |name: &str, host: Option<&str>| Address::Endpoint {
            name: name.to_owned(),
            host: host.map(str::to_owned),
        };
        let mut env = Envelope::new(ep(from, host), ep("sup", None), kind, "x".to_owned());
        env.data = data;
        StoredMessage {
            envelope: env,
            to_endpoint: "sup".into(),
            read: false,
            state: None,
            progress: None,
        }
    }

    fn snap(open: &[&str]) -> MailSnapshot {
        MailSnapshot {
            open: open.iter().map(|s| s.to_string()).collect(),
            supervisors: HashMap::from([("w1".to_owned(), "sup".to_owned())]),
        }
    }

    #[test]
    fn an_approval_request_is_stale_once_it_is_no_longer_open() {
        let m = mail(
            "w1",
            None,
            MessageKind::Tell,
            Some(json!({ "mail": "approval_needed", "request_id": "r1" })),
        );
        assert_eq!(classify(&m, "sup", &snap(&["r1"]), true), Verdict::Take);
        assert_eq!(classify(&m, "sup", &snap(&[]), true), Verdict::Drop);
        assert_eq!(classify(&m, "sup", &snap(&[]), false), Verdict::Drop);
        // From a paired host it cannot be checked here.
        let remote = mail(
            "w1",
            Some("vps"),
            MessageKind::Tell,
            Some(json!({ "mail": "approval_needed", "request_id": "r1" })),
        );
        assert_eq!(classify(&remote, "sup", &snap(&[]), true), Verdict::Take);
    }

    #[test]
    fn progress_from_a_supervised_worker_and_resumed_notices_are_info() {
        let tell = mail("w1", None, MessageKind::Tell, None);
        assert_eq!(classify(&tell, "sup", &snap(&[]), true), Verdict::Leave);
        assert_eq!(classify(&tell, "sup", &snap(&[]), false), Verdict::Take);
        // Not its supervisor, or not a worker: a peer's tell is a decision for the reader.
        assert_eq!(classify(&tell, "other", &snap(&[]), true), Verdict::Take);
        let peer = mail("claude.p.1", None, MessageKind::Tell, None);
        assert_eq!(classify(&peer, "sup", &snap(&[]), true), Verdict::Take);
        let resumed = mail(
            "w1",
            None,
            MessageKind::Tell,
            Some(json!({ "mail": "resumed" })),
        );
        assert_eq!(classify(&resumed, "sup", &snap(&[]), true), Verdict::Leave);
        // Supervisor mail that marks its kind, and an ask, are actionable.
        for kind in ["turn_ended", "exited"] {
            let m = mail("w1", None, MessageKind::Tell, Some(json!({ "mail": kind })));
            assert_eq!(classify(&m, "sup", &snap(&[]), true), Verdict::Take);
        }
        let ask = mail("w1", None, MessageKind::Ask, None);
        assert_eq!(classify(&ask, "sup", &snap(&[]), true), Verdict::Take);
    }

    #[test]
    fn a_tmux_pane_gets_the_text_literally_then_enter_on_its_own_server() {
        let pane = Pane {
            tmux_pane: Some("%3".into()),
            tmux_socket: Some("/tmp/tmux-501/default".into()),
            ..Pane::default()
        };
        let cmds = pane.commands("hi; rm -rf x");
        let args: Vec<_> = cmds
            .iter()
            .map(|c| (c.prog.as_str(), c.args.join(" ")))
            .collect();
        assert_eq!(
            args,
            [
                (
                    "tmux",
                    "-S /tmp/tmux-501/default send-keys -t %3 -l hi; rm -rf x".to_owned()
                ),
                (
                    "tmux",
                    "-S /tmp/tmux-501/default send-keys -t %3 Enter".to_owned()
                ),
            ]
        );
        assert!(Pane::default().commands("x").is_empty());
        assert!(needs_pane_nudge(AgentKind::Agy));
        assert!(!needs_pane_nudge(AgentKind::Claude));
    }

    #[test]
    fn a_short_text_is_left_alone_and_a_long_one_fits_the_cap_with_its_note() {
        assert_eq!(capped("short", 2000, "fleetos_inbox"), "short");
        let exact = "é".repeat(2000);
        assert_eq!(capped(&exact, 2000, "fleetos_inbox"), exact);

        let long = "é".repeat(5000);
        let cut = capped(&long, 2000, "fleetos_inbox");
        assert!(cut.chars().count() <= 2000, "{}", cut.chars().count());
        let (kept, note) = cut.split_once('\n').expect("note on its own line");
        let more = 5000 - kept.chars().count();
        assert_eq!(note, format!("(cut, {more} more characters: fleetos_inbox)"));
        assert!(long.starts_with(kept));
        // Nearly all of the cap is the text itself.
        assert!(kept.chars().count() > 1900, "{}", kept.chars().count());
    }
}
