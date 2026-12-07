//! The message plane beyond send and reply, DESIGN.md sections 5.1 and 5.2: where an ask is
//! (its state and progress), and the receipts that carry both back to the host that asked.

use fleetos_proto::{AskState, Expects, Ref, ReplyStatus};
use fleetos_store::StoredMessage;

use super::*;

/// Asks whose deadline passed while a turn may still answer them (DESIGN.md section 5.2).
#[derive(Default)]
pub(super) struct Expired {
    ids: Mutex<HashSet<Uuid>>,
    notify: Notify,
}

impl Expired {
    fn mark(&self, id: Uuid) {
        self.ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id);
        self.notify.notify_waiters();
    }

    fn forget(&self, id: Uuid) {
        self.ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
    }

    /// Resolves once `id` has expired: race a turn against it.
    pub(super) async fn of(&self, id: Uuid) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self
                .ids
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&id)
            {
                return;
            }
            notified.await;
        }
    }
}

/// What a woken turn is doing, by the ask it answers, so an asker can tell slow from stuck
/// (`answering` in `fleetos_wait`). In memory: a turn does not outlive the daemon.
#[derive(Default)]
pub(super) struct Answering {
    asks: Mutex<HashMap<Uuid, Activity>>,
}

struct Activity {
    started: Instant,
    /// The turn's last event, for a driver that reports them (warm answerers).
    last: Option<Instant>,
    doing: Option<String>,
}

/// Most open asks `asks` lists.
const ASKS_MAX: usize = 200;

/// Longest first line of an ask's text that `asks` shows, in characters.
const ASK_TEXT_MAX: usize = 120;

/// Longest `doing` line, in characters.
const DOING_MAX: usize = 120;

impl Answering {
    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, Activity>> {
        self.asks.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn started(&self, ask: Uuid) {
        let a = Activity {
            started: Instant::now(),
            last: None,
            doing: None,
        };
        self.lock().insert(ask, a);
    }

    /// The turn did something; `doing` names it when it is a tool call.
    pub(super) fn touch(&self, ask: Uuid, doing: Option<String>) {
        if let Some(a) = self.lock().get_mut(&ask) {
            a.last = Some(Instant::now());
            if let Some(d) = doing {
                a.doing = Some(d.chars().take(DOING_MAX).collect());
            }
        }
    }

    pub(super) fn ended(&self, ask: Uuid) {
        self.lock().remove(&ask);
    }

    /// `{for_s, quiet_s?, doing?}` while a turn answers `ask`: how long it has run, how long
    /// since its last event, and its last tool call.
    pub(super) fn of(&self, ask: Uuid) -> Option<Value> {
        let asks = self.lock();
        let a = asks.get(&ask)?;
        let mut v = json!({ "for_s": a.started.elapsed().as_secs() });
        if let Some(last) = a.last {
            v["quiet_s"] = json!(last.elapsed().as_secs());
        }
        if let Some(d) = &a.doing {
            v["doing"] = json!(d);
        }
        Some(v)
    }
}

/// Why a wake ended at its ask's deadline. It starts as a wall-clock timeout does, so the
/// wake's measure counts it as `timeout` (stats::wake_ended).
pub(super) const DEADLINE_PASSED: &str = "timed out: the ask's deadline passed";

/// Most targets one fan-out ask has (DESIGN.md section 5.2).
pub(super) const MAX_TARGETS: usize = 5;

/// `to` of a send: one address, or several for a fan-out ask.
#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum Targets {
    One(String),
    Many(Vec<String>),
}

impl Targets {
    pub(super) fn len(&self) -> usize {
        match self {
            Targets::One(_) => 1,
            Targets::Many(v) => v.len(),
        }
    }

    /// The address when there is exactly one.
    pub(super) fn one(&self) -> Option<&str> {
        match self {
            Targets::One(s) => Some(s),
            Targets::Many(v) if v.len() == 1 => Some(&v[0]),
            Targets::Many(_) => None,
        }
    }
}

/// A reply's `status` argument: `ok` (or none) is a plain answer.
pub(super) fn reply_status(s: Option<&str>) -> Result<Option<ReplyStatus>, RpcError> {
    match s {
        None | Some("ok") => Ok(None),
        Some("declined") => Ok(Some(ReplyStatus::Declined)),
        Some("busy") => Ok(Some(ReplyStatus::Busy)),
        Some(other) => Err(RpcError::invalid_params(format!(
            "status is ok, declined or busy, not {other}"
        ))),
    }
}

/// Check `refs` and make each relative path absolute against the sender's `cwd`, so the
/// receiver, in another directory, can open it (DESIGN.md section 5).
pub(super) fn checked_refs(mut refs: Vec<Ref>, cwd: Option<&str>) -> Result<Vec<Ref>, RpcError> {
    if refs.len() > fleetos_proto::MAX_REFS {
        return Err(RpcError::invalid_params(format!(
            "at most {} refs",
            fleetos_proto::MAX_REFS
        )));
    }
    for r in &mut refs {
        r.validate()
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        // Only the receiving daemon says what is remote.
        r.remote = false;
        if let (Some(p), Some(cwd)) = (&r.path, cwd)
            && !std::path::Path::new(p).is_absolute()
        {
            r.path = Some(std::path::Path::new(cwd).join(p).display().to_string());
        }
    }
    Ok(refs)
}

/// Longest `shape` hint kept, in characters.
pub(super) const SHAPE_MAX: usize = 300;

/// A woken turn's final text made a reply (DESIGN.md section 5.2). Text that starts with
/// `declined:` or `busy:` (any case) is a reply of that status, the reason after it. For an ask
/// that expects json: its `data`, else the JSON in its text, else a `note` that there was
/// none. Never dropped.
pub(super) fn settle(ask: &Envelope, reply: &mut Envelope) {
    if reply.status.is_none() {
        let text = reply.body.text.trim_start();
        for (prefix, status) in [("declined:", ReplyStatus::Declined), ("busy:", ReplyStatus::Busy)] {
            if text.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix)) {
                reply.body.text = text[prefix.len()..].trim().to_owned();
                reply.status = Some(status);
                break;
            }
        }
    }
    if ask.expects != Some(Expects::Json) || reply.data.is_some() {
        return;
    }
    reply.data = fleetos_proto::json_in(&reply.body.text);
    if reply.data.is_none() && reply.status.is_none() {
        reply.note = Some("the answer had no valid JSON data".into());
    }
}

/// A reply's `data` argument: a JSON value, or JSON in a string (the form every client's
/// schema takes). Text that is not JSON is no data.
pub(super) fn data_arg(v: Option<Value>) -> Option<Value> {
    match v? {
        Value::Null => None,
        Value::String(s) => serde_json::from_str(&s).ok(),
        other => Some(other),
    }
}

/// Longest progress line kept, in characters.
pub(super) const PROGRESS_MAX: usize = 200;

#[derive(Deserialize)]
pub(super) struct ProgressParams {
    #[serde(rename = "as")]
    caller: String,
    /// Default: the ask the caller is answering.
    message_id: Option<Uuid>,
    text: String,
}

impl Daemon {
    /// What a waiter on `thread` learns about its asks there that are still open: their
    /// `state`, for one ask (DESIGN.md section 5.1).
    pub(super) fn ask_status(
        &self,
        caller: &str,
        thread: Uuid,
    ) -> Result<serde_json::Map<String, Value>, RpcError> {
        let asks = self.store().asks_from(thread, caller).map_err(store_err)?;
        let open: Vec<&StoredMessage> = asks
            .iter()
            .filter(|m| m.state.is_some_and(AskState::is_open))
            .collect();
        let mut out = serde_json::Map::new();
        let mut targets: Vec<&str> = asks.iter().map(|m| m.to_endpoint.as_str()).collect();
        targets.sort_unstable();
        targets.dedup();
        if targets.len() > 1 {
            // Asks to several agents (a fan-out): each open one, by target.
            let waiting: Vec<Value> = open
                .iter()
                .map(|m| {
                    let mut w = json!({ "to": m.to_endpoint, "state": m.state });
                    if let Some(p) = &m.progress {
                        w["progress"] = json!(p);
                    }
                    if let Some(a) = self.answering.of(m.envelope.id) {
                        w["answering"] = a;
                    }
                    w
                })
                .collect();
            if !waiting.is_empty() {
                out.insert("waiting_on".into(), json!(waiting));
            }
        } else if let [one] = open.as_slice() {
            out.insert("state".into(), json!(one.state));
            if let Some(p) = &one.progress {
                out.insert("progress".into(), json!(p));
            }
            if let Some(a) = self.answering.of(one.envelope.id) {
                out.insert("answering".into(), a);
            }
        }
        Ok(out)
    }

    /// Every open ask on this machine, newest first, for `fleetos console`: who asked whom, where
    /// it is, and what the turn answering it is doing. Asks past their time to live are left
    /// out; nothing will answer them.
    pub(super) fn asks(&self) -> RpcResult {
        let now = OffsetDateTime::now_utc();
        let asks = self.store().open_asks().map_err(store_err)?;
        let rows: Vec<Value> = asks
            .iter()
            .rev()
            .filter(|m| !m.envelope.is_expired(now))
            .take(ASKS_MAX)
            .map(|m| {
                let text = m.envelope.body.text.lines().next().unwrap_or("");
                let mut row = json!({
                    "id": m.envelope.id,
                    "thread": m.envelope.thread,
                    "from": m.envelope.from.to_string(),
                    "to": m.to_endpoint,
                    "state": m.state,
                    "text": text.chars().take(ASK_TEXT_MAX).collect::<String>(),
                    "created_at": m.envelope.created_at.unix_timestamp(),
                });
                if let Some(p) = &m.progress {
                    row["progress"] = json!(p);
                }
                if let Some(a) = self.answering.of(m.envelope.id) {
                    row["answering"] = a;
                }
                row
            })
            .collect();
        Ok(json!(rows))
    }

    /// How many asks `caller` has open on `thread`.
    pub(super) fn open_asks(&self, caller: &str, thread: Uuid) -> Result<usize, RpcError> {
        Ok(self
            .store()
            .asks_from(thread, caller)
            .map_err(store_err)?
            .iter()
            .filter(|m| m.state.is_some_and(AskState::is_open))
            .count())
    }

    /// One ask to each of several targets, on one thread (DESIGN.md section 5.2), or one tell
    /// to each, every tell on its own thread with its own id (`ids`, in `to_endpoint` order).
    /// A target that cannot be reached is reported in `failed`; the call fails only if none
    /// could be.
    pub(super) fn fan_out(self: &Arc<Self>, p: SendParams) -> RpcResult {
        let Some(Targets::Many(targets)) = p.to.clone() else {
            return Err(RpcError::invalid_params("a fan-out has a list of targets"));
        };
        let ask = p.kind == MessageKind::Ask;
        if p.thread.is_some() {
            return Err(RpcError::invalid_params("a follow-up goes to one target"));
        }
        if targets.len() > MAX_TARGETS {
            return Err(RpcError::invalid_params(format!(
                "at most {MAX_TARGETS} targets"
            )));
        }
        let mut thread: Option<Uuid> = None;
        let (mut to, mut failed, mut woken) = (Vec::new(), Vec::new(), false);
        let mut ids = Vec::new();
        let mut first_error = None;
        for t in targets {
            let mut q = p.clone();
            q.to = Some(Targets::One(t.clone()));
            q.fan_thread = thread.filter(|_| ask);
            match self.send_now(q) {
                Ok(sent) => {
                    thread = thread.or_else(|| serde_json::from_value(sent["thread"].clone()).ok());
                    ids.push(sent["id"].clone());
                    woken |= sent["woken"] == json!(true);
                    to.push(sent["to_endpoint"].clone());
                }
                Err(e) => {
                    let why = match e.reason() {
                        Some(code) => format!("{code}: {}", e.message),
                        None => e.message.clone(),
                    };
                    failed.push(json!({ "to": t, "error": why }));
                    first_error.get_or_insert(e);
                }
            }
        }
        let Some(thread) = thread else {
            return Err(first_error.unwrap_or_else(|| RpcError::invalid_params("no targets")));
        };
        let mut out = if ask {
            json!({ "thread": thread, "to_endpoint": to, "woken": woken })
        } else {
            json!({ "ids": ids, "to_endpoint": to, "woken": woken })
        };
        if !failed.is_empty() {
            out["failed"] = json!(failed);
        }
        Ok(out)
    }

    /// Where a follow-up ask on `thread` goes (DESIGN.md section 5.2): to `to` if given, else
    /// to the one endpoint that answered the caller there. A `to` of a kind (`claude`,
    /// `codex@fleetos`) that one answerer there is goes to that answerer, not to a new session.
    /// Returns the address and the reply it follows, which becomes its `reply_to`.
    pub(super) fn follow_up(
        &self,
        caller: &str,
        thread: Uuid,
        to: Option<&str>,
    ) -> Result<(Address, Option<Uuid>), RpcError> {
        let log = self
            .store()
            .log(Some(thread), u32::MAX)
            .map_err(store_err)?;
        let mine =
            |a: &Address| matches!(a, Address::Endpoint { name, host: None } if name == caller);
        if !log
            .iter()
            .any(|m| m.to_endpoint == caller || mine(&m.envelope.from))
        {
            return Err(RpcError::app(
                "unknown_thread",
                format!("you have no messages on thread {thread}"),
            ));
        }
        let replies: Vec<&Envelope> = log
            .iter()
            .filter(|m| m.envelope.kind == MessageKind::Reply && m.to_endpoint == caller)
            .map(|m| &m.envelope)
            .collect();
        let to = match to {
            Some(t) => {
                let to = t
                    .parse::<Address>()
                    .map_err(|e| RpcError::invalid_params(e.to_string()))?;
                answerer_of_kind(&to, &replies).unwrap_or(to)
            }
            None => {
                let mut answerers: Vec<&Address> = Vec::new();
                for r in &replies {
                    if !answerers.contains(&&r.from) {
                        answerers.push(&r.from);
                    }
                }
                match answerers.as_slice() {
                    [one] => (*one).clone(),
                    [] => {
                        return Err(RpcError::app(
                            "no_answer_yet",
                            "nobody answered you on this thread yet; give `to`",
                        ));
                    }
                    _ => {
                        return Err(RpcError::app(
                            "ambiguous_thread",
                            format!(
                                "several agents answered on this thread; give `to`: {}",
                                answerers
                                    .iter()
                                    .map(|a| a.to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        ));
                    }
                }
            }
        };
        let follows = replies.iter().rev().find(|r| r.from == to).map(|r| r.id);
        Ok((to, follows))
    }

    /// `fleetos_progress`: the answerer's latest line on an ask it is working on (DESIGN.md
    /// section 5.1). Not mail: it wakes nobody and ends no wait.
    pub(super) fn progress(self: &Arc<Self>, p: ProgressParams) -> RpcResult {
        let text: String = p.text.trim().chars().take(PROGRESS_MAX).collect();
        let ask = {
            let store = self.store();
            self.check_caller(&store, &p.caller)?;
            let id = match p.message_id {
                Some(id) => id,
                None => store
                    .answering(&p.caller)
                    .map_err(store_err)?
                    .ok_or_else(|| {
                        RpcError::app("no_open_ask", "you are answering no ask; give message_id")
                    })?,
            };
            let ask = store
                .message(id)
                .map_err(store_err)?
                .filter(|m| m.envelope.kind == MessageKind::Ask)
                .ok_or_else(|| RpcError::app("unknown_message", format!("no ask {id}")))?;
            if ask.to_endpoint != p.caller {
                return Err(RpcError::app(
                    "not_addressed_to_you",
                    format!("ask {id} was sent to {}", ask.to_endpoint),
                ));
            }
            if !store.set_progress(id, &text).map_err(store_err)? {
                return Err(RpcError::app("expired", format!("ask {id} has ended")));
            }
            ask.envelope
        };
        self.receipt(&ask, None, Some(&text));
        Ok(json!({ "id": ask.id }))
    }

    /// Fail `ask` at its deadline if it is still open then (DESIGN.md section 5.2).
    pub(super) fn arm_deadline(self: &Arc<Self>, ask: &Envelope) {
        let Some(at) = ask.deadline() else {
            return;
        };
        let wait = (at - OffsetDateTime::now_utc()).max(time::Duration::ZERO);
        let wait = Duration::try_from(wait).unwrap_or(Duration::ZERO);
        let d = self.clone();
        let ask = ask.clone();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            d.expire(&ask);
        });
    }

    /// The deadline of `ask` passed: withdraw it, stop a turn answering it, and (for a local
    /// sender) post the `timeout` error. A sender on another host gets it from its own daemon,
    /// which ran the same timer.
    fn expire(self: &Arc<Self>, ask: &Envelope) {
        let withdrawn = match self.store().withdraw(ask.id, OffsetDateTime::now_utc()) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("fleetosd: could not withdraw {}: {e}", ask.id);
                return;
            }
        };
        if !withdrawn {
            return; // answered or failed in time
        }
        self.expired.mark(ask.id);
        if let Address::Endpoint { name, host: None } = &ask.from {
            let secs = ask.deadline_s.unwrap_or(0);
            let err = ask.error(
                ask.to.clone(),
                "timeout",
                format!("no answer within its deadline of {secs}s"),
            );
            if let Err(e) = self.store().insert(&err, name) {
                eprintln!("fleetosd: could not store timeout: {e}");
            }
        }
        self.notify.notify_waiters();
        // A turn still racing it sees the mark; one that has not started finds it ended.
        let d = self.clone();
        let id = ask.id;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            d.expired.forget(id);
        });
    }

    /// After a restart: the deadlines of the asks still open.
    pub(super) fn rearm_deadlines(self: &Arc<Self>) {
        match self.store().open_asks() {
            Ok(asks) => asks.iter().for_each(|m| self.arm_deadline(&m.envelope)),
            Err(e) => eprintln!("fleetosd: open asks: {e}"),
        }
    }

    /// The working directory an endpoint registered with.
    pub(super) fn cwd_of(&self, name: &str) -> Option<String> {
        self.store()
            .endpoint(name)
            .ok()
            .flatten()
            .and_then(|e| e.cwd)
    }

    /// Whether an ask was answered or failed already.
    pub(super) fn ask_ended(&self, id: Uuid) -> bool {
        matches!(self.store().message(id), Ok(Some(m)) if m.state.is_some_and(|s| !s.is_open()))
    }

    /// The target took these messages (a wait, an inbox, a nudge): an ask among them that came
    /// from a paired host is `read` there too.
    pub(super) fn took(self: &Arc<Self>, msgs: &[StoredMessage]) {
        for m in msgs {
            if m.envelope.kind == MessageKind::Ask {
                self.receipt(&m.envelope, Some(AskState::Read), None);
            }
        }
    }

    /// Tell the host an ask came from that it moved (DESIGN.md section 5.1). Nothing for a
    /// local ask; best effort for a remote one.
    pub(super) fn receipt(
        self: &Arc<Self>,
        ask: &Envelope,
        state: Option<AskState>,
        progress: Option<&str>,
    ) {
        let Address::Endpoint {
            host: Some(host), ..
        } = &ask.from
        else {
            return;
        };
        let mut r = json!({ "op": "receipt", "id": ask.id });
        if let Some(s) = state {
            r["state"] = json!(s);
        }
        if let Some(p) = progress {
            r["progress"] = json!(p);
        }
        self.send_receipt(host, r);
    }
}

/// The one endpoint among those in `replies` that `to`, an address of a kind, names: same kind,
/// same project when it gives one, same host. `None` for another address, or for none or
/// several such endpoints.
fn answerer_of_kind(to: &Address, replies: &[&Envelope]) -> Option<Address> {
    let Address::Kind { kind, project, host } = to else {
        return None;
    };
    let mut found: Option<&Address> = None;
    for r in replies {
        let Address::Endpoint { name, host: from_host } = &r.from else {
            continue;
        };
        // An endpoint is named `<kind>.<project>.<n>`, and the project may have dots.
        let Some((prefix, _)) = name.rsplit_once('.') else {
            continue;
        };
        let fits = match project {
            Some(p) => prefix == format!("{kind}.{p}"),
            None => prefix.starts_with(&format!("{kind}.")),
        };
        if fits && from_host == host {
            match found {
                Some(f) if f != &r.from => return None,
                _ => found = Some(&r.from),
            }
        }
    }
    found.cloned()
}
