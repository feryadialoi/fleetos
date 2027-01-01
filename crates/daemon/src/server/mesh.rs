//! The mesh side of fleetosd, DESIGN.md section 12.1: paired hosts, their connections, and the
//! outbox that carries envelopes to them.
//!
//! Host labels are local: this machine calls the VPS `vps`, the VPS calls this machine `mac`.
//! A receiver rewrites an envelope's `from` to its own label for the sender (so a reply finds
//! the way back) and drops the host from `to`. Only direct peers are reachable; no relaying.
//!
//! Every envelope to another host goes through the outbox: it stays there until the peer has
//! acked it, so a reply survives the connection dropping. A peer that refuses an envelope
//! (unknown endpoint, hop limit) gets it bounced to the local sender as an `error` message.
//!
//! Control calls (DESIGN.md section 9.6) are not queued: each is one request and its answer, and
//! only a host paired with `--control` may make them here.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleetos_mesh::{Connection, Identity, Mesh, Trust};
use fleetos_proto::{Address, AgentKind, AskState, Envelope, MessageKind};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::Notify;

use super::control::HUMAN;
use super::{Daemon, MAX_WAIT_S, RpcResult, ServeError, params, store_err, to_value};
use crate::paths::Paths;
use crate::rpc::RpcError;

/// How long a host just dialed has to answer.
const HELLO_WITHIN: Duration = Duration::from_secs(10);

pub(super) struct MeshState {
    net: Mesh,
    trust: Trust,
    listen: Option<SocketAddr>,
    listening: AtomicBool,
    /// label -> the open connection to that host, whichever side dialed.
    conns: Mutex<HashMap<String, Connection>>,
    /// label -> held while that host's outbox is being sent, so envelopes go in order.
    flushing: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Labels with a dial loop running.
    dialing: Mutex<std::collections::HashSet<String>>,
    /// A pairing changed, so a dial or a wait to dial may be after an old address.
    paired: Notify,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl MeshState {
    pub(super) fn new(paths: &Paths, listen: Option<SocketAddr>) -> Result<Self, ServeError> {
        let identity = Identity::load_or_create(&paths.mesh())
            .map_err(|e| ServeError::Config(format!("mesh identity: {e}")))?;
        let trust: Trust = Arc::default();
        let net = Mesh::new(identity, trust.clone())
            .map_err(|e| ServeError::Config(format!("mesh: {e}")))?;
        Ok(MeshState {
            net,
            trust,
            listen,
            listening: AtomicBool::new(false),
            conns: Mutex::new(HashMap::new()),
            flushing: Mutex::new(HashMap::new()),
            dialing: Mutex::new(Default::default()),
            paired: Notify::new(),
        })
    }

    pub(super) async fn close(&self) {
        self.net.close().await;
    }

    pub(super) fn connection(&self, label: &str) -> Option<Connection> {
        lock(&self.conns)
            .get(label)
            .filter(|c| c.close_reason().is_none())
            .cloned()
    }

    /// Start accepting once a host is paired (DESIGN.md section 11: no listener before that).
    fn ensure_listening(&self) {
        let Some(addr) = self.listen else { return };
        if self.listening.swap(true, Ordering::SeqCst) {
            return;
        }
        match self.net.listen(addr) {
            Ok(()) => eprintln!("fleetosd: mesh listening on {addr}"),
            Err(e) => {
                self.listening.store(false, Ordering::SeqCst);
                eprintln!("fleetosd: mesh cannot listen on {addr}: {e}");
            }
        }
    }
}

#[derive(Deserialize)]
struct PairParams {
    label: String,
    fingerprint: String,
    addr: Option<String>,
    /// Let this host control the workers on this machine. Left out, it is cleared.
    #[serde(default)]
    control: bool,
    /// Made by `fleetos login`, see `Host::link`.
    link: Option<String>,
}

#[derive(Deserialize)]
struct LabelParams {
    label: String,
}

/// A host label goes in addresses after `@`, so it must not contain `@` or `.`.
fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 32
        && l.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !l.starts_with('-')
}

/// The control plane methods (DESIGN.md section 9.4), local or across the mesh.
pub(super) const CONTROL: [&str; 11] = [
    "spawn", "dispatch", "status", "watch", "steer", "approve", "cancel", "kill", "tasks",
    "handover", "result",
];

/// The control methods that only read, so their callers need not name themselves.
const READS: [&str; 4] = ["status", "watch", "tasks", "result"];

/// Take the host a control call is for out of its params: the `host` field, or the `@<host>` of
/// a worker name (`worker`, or a handover's `to`). `None` for a call on this machine.
fn take_host(p: &mut Value) -> Result<Option<String>, RpcError> {
    let Some(map) = p.as_object_mut() else {
        return Ok(None);
    };
    let mut host = match map.remove("host") {
        None | Some(Value::Null) => None,
        Some(Value::String(h)) => Some(h),
        Some(_) => return Err(RpcError::invalid_params("host must be a string")),
    };
    for key in ["worker", "to"] {
        let split = map
            .get(key)
            .and_then(Value::as_str)
            .and_then(|w| w.split_once('@'))
            .map(|(w, h)| (w.to_owned(), h.to_owned()));
        if let Some((worker, at)) = split {
            if host.as_ref().is_some_and(|h| *h != at) {
                return Err(RpcError::invalid_params(
                    "host and the worker's @host differ",
                ));
            }
            map.insert(key.into(), json!(worker));
            host = Some(at);
        }
    }
    Ok(host)
}

/// Mark the worker names in `host`'s answer to `method` with `@<host>`, so they can be used
/// from here as they are.
fn qualify(method: &str, answer: &mut Value, host: &str) {
    let at = |v: Option<&mut Value>| {
        if let Some(v) = v
            && let Some(name) = v.as_str()
        {
            *v = json!(format!("{name}@{host}"));
        }
    };
    match method {
        "spawn" => at(answer.get_mut("name")),
        "dispatch" | "handover" => at(answer.get_mut("worker")),
        "kill" => {
            let stopped = answer.get_mut("stopped").and_then(Value::as_array_mut);
            for worker in stopped.into_iter().flatten() {
                at(Some(worker));
            }
        }
        "status" | "tasks" => {
            let (key, above) = match method {
                "status" => ("name", "supervisor"),
                _ => ("worker", "worker_supervisor"),
            };
            for item in answer.as_array_mut().into_iter().flatten() {
                at(item.get_mut(key));
                // A supervisor without a host is a worker over there.
                let above = item.get_mut(above);
                at(above.filter(|s| s.as_str().is_some_and(|s| !s.contains('@'))));
            }
        }
        "result" => at(answer.get_mut("worker")),
        "watch" => {
            at(answer.get_mut("task").and_then(|t| t.get_mut("worker")));
            let events = answer.get_mut("events").and_then(Value::as_array_mut);
            for event in events.into_iter().flatten() {
                at(event.get_mut("worker"));
            }
        }
        _ => {}
    }
}

/// Whether `supervisor` is a caller on the paired host `host`.
pub(super) fn supervised_from(supervisor: &str, host: &str) -> bool {
    supervisor.split_once('@').is_some_and(|(_, h)| h == host)
}

/// The answer for an agent only the asking computer knows (specs/own-agents.md R-013).
fn unknown_agent(id: &str) -> Value {
    let here = AgentKind::workers().iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ");
    json!({ "ok": false, "reason": "unknown_agent", "message": format!("this computer has no agent called {id}; it has {here}") })
}

pub(super) fn refusal(e: &RpcError) -> Value {
    json!({ "ok": false, "reason": e.reason().unwrap_or("error"), "message": e.message })
}

impl Daemon {
    /// Load the paired hosts, start listening if configured, accept, and dial every host with
    /// an address.
    pub(super) fn start_mesh(self: &Arc<Self>) -> Result<(), ServeError> {
        let hosts = self.store().hosts()?;
        {
            let mut t = self.mesh.trust.write().unwrap_or_else(|p| p.into_inner());
            for h in &hosts {
                t.insert(h.fingerprint.clone(), h.label.clone());
            }
        }
        if !hosts.is_empty() {
            self.mesh.ensure_listening();
        }
        let d = self.clone();
        tokio::spawn(async move {
            while let Some((label, conn)) = d.mesh.net.accept().await {
                eprintln!("fleetosd: mesh host {label} connected");
                d.attach(label, conn);
            }
        });
        for h in hosts {
            if h.addr.is_some() {
                self.start_dialing(h.label);
            }
        }
        eprintln!("fleetosd: mesh fingerprint {}", self.mesh.net.fingerprint());
        Ok(())
    }

    /// Use `conn` for `label`: answer its requests and send it what is waiting.
    fn attach(self: &Arc<Self>, label: String, conn: Connection) {
        lock(&self.mesh.conns).insert(label.clone(), conn.clone());
        self.host_event(&label, "computer_online");
        self.give_events(&label);
        let d = self.clone();
        let from = label.clone();
        let served = conn.clone();
        let (d2, from2, served2) = (d.clone(), from.clone(), served.clone());
        tokio::spawn(fleetos_mesh::serve(
            conn.clone(),
            move |req| {
                let d = d.clone();
                let from = from.clone();
                let conn = served.clone();
                async move { d.on_request(&from, &conn, req).await }
            },
            move |req, stream| {
                let d = d2.clone();
                let from = from2.clone();
                let conn = served2.clone();
                async move { d.on_terminal(&from, &conn, req, stream).await }
            },
        ));
        let d = self.clone();
        tokio::spawn(async move {
            d.flush(&label).await;
            let reason = conn.closed().await;
            let mut conns = lock(&d.mesh.conns);
            if conns
                .get(&label)
                .is_some_and(|c| c.stable_id() == conn.stable_id())
            {
                conns.remove(&label);
            }
            // A new connection may be in its place already.
            let gone = !conns.contains_key(&label);
            drop(conns);
            if gone {
                d.host_event(&label, "computer_offline");
            }
            eprintln!("fleetosd: mesh host {label} disconnected: {reason}");
        });
    }

    /// Keep a connection to `label` open while it is paired with an address.
    fn start_dialing(self: &Arc<Self>, label: String) {
        if !lock(&self.mesh.dialing).insert(label.clone()) {
            return;
        }
        let d = self.clone();
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                // Taken before the address is read, so no pairing after that is missed.
                let paired = d.mesh.paired.notified();
                tokio::pin!(paired);
                paired.as_mut().enable();
                let host = match d.store().host(&label) {
                    Ok(Some(h)) => h,
                    _ => break,
                };
                let Some(addr) = host.addr.as_deref() else {
                    break;
                };
                if let Some(conn) = d.mesh.connection(&label) {
                    conn.closed().await;
                    continue;
                }
                let connect = async {
                    // IPv4 first: a listener on 0.0.0.0 is not there at the name's IPv6 address,
                    // and one on [::] is at both.
                    let found = tokio::net::lookup_host(addr).await;
                    match found.map(|a| a.min_by_key(std::net::SocketAddr::is_ipv6)) {
                        Ok(Some(sa)) => d.mesh.net.connect(sa, &host.fingerprint).await,
                        Ok(None) => {
                            Err(fleetos_mesh::MeshError(format!("{addr} resolves to nothing")))
                        }
                        Err(e) => Err(e.into()),
                    }
                };
                // The other side refuses our certificate only after the connection seems made: one
                // that answers has taken it. Any answer does, also to an op it does not know.
                let dial = async {
                    let conn = connect.await?;
                    let hello = json!({ "op": "hello" });
                    match tokio::time::timeout(HELLO_WITHIN, fleetos_mesh::request(&conn, &hello)).await {
                        Ok(Ok(_)) => Ok(conn),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(fleetos_mesh::MeshError("no answer".into())),
                    }
                };
                // An attempt at a port nothing is on takes a minute to time out.
                let dialed = tokio::select! {
                    dialed = dial => dialed,
                    () = &mut paired => {
                        backoff = Duration::from_secs(1);
                        continue;
                    }
                };
                match dialed {
                    Ok(conn) => {
                        eprintln!("fleetosd: mesh dialed {label} at {addr}");
                        backoff = Duration::from_secs(1);
                        d.attach(label.clone(), conn);
                    }
                    Err(e) => {
                        eprintln!(
                            "fleetosd: mesh cannot reach {label} at {addr}: {e} (retry in {}s)",
                            backoff.as_secs()
                        );
                        tokio::select! {
                            () = tokio::time::sleep(backoff) => {
                                backoff = (backoff * 2).min(Duration::from_secs(30));
                            }
                            () = &mut paired => backoff = Duration::from_secs(1),
                        }
                    }
                }
            }
            lock(&d.mesh.dialing).remove(&label);
        });
    }

    /// Queue `env` for `host` and try to send it now.
    pub(super) fn forward(self: &Arc<Self>, host: &str, env: &Envelope) -> Result<(), RpcError> {
        {
            let store = self.store();
            if store.host(host).map_err(store_err)?.is_none() {
                return Err(RpcError::app(
                    "unknown_host",
                    format!("{host} is not a paired host (fleetos hosts)"),
                ));
            }
            store.outbox_push(host, env).map_err(store_err)?;
        }
        let d = self.clone();
        let host = host.to_owned();
        tokio::spawn(async move { d.flush(&host).await });
        Ok(())
    }

    /// Send `host` its outbox in order, while connected. An envelope leaves the outbox once the
    /// peer answered for it; a transport error leaves it for the next connection.
    async fn flush(self: &Arc<Self>, host: &str) {
        let gate = lock(&self.mesh.flushing)
            .entry(host.to_owned())
            .or_default()
            .clone();
        let _held = gate.lock().await;
        let Some(conn) = self.mesh.connection(host) else {
            return;
        };
        let queued = match self.store().outbox(host) {
            Ok(q) => q,
            Err(e) => {
                eprintln!("fleetosd: outbox for {host}: {e}");
                return;
            }
        };
        for env in queued {
            let resp = tokio::time::timeout(
                Duration::from_secs(30),
                fleetos_mesh::request(&conn, &json!({ "op": "deliver", "envelope": env })),
            )
            .await;
            match resp {
                Ok(Ok(v)) => {
                    if let Err(e) = self.store().outbox_remove(env.id) {
                        eprintln!("fleetosd: outbox remove: {e}");
                    }
                    if v["ok"] != json!(true) {
                        let reason = v["reason"].as_str().unwrap_or("refused");
                        let message = v["message"].as_str().unwrap_or("");
                        self.bounce(host, &env, reason, message);
                    } else if env.kind == MessageKind::Ask && v["woken"] == json!(false) {
                        // In a live inbox there; a woken target stays `queued` until it reads.
                        let _ = self.store().set_state(env.id, AskState::Delivered);
                    }
                }
                Ok(Err(e)) => {
                    eprintln!("fleetosd: mesh send to {host} failed, kept in outbox: {e}");
                    return;
                }
                Err(_) => {
                    eprintln!("fleetosd: mesh send to {host} timed out, kept in outbox");
                    return;
                }
            }
        }
    }

    /// Send a receipt (DESIGN.md section 5.1) to `host` if it is connected. Never queued: a
    /// lost receipt only leaves the sender's view of the state behind.
    pub(super) fn send_receipt(self: &Arc<Self>, host: &str, receipt: Value) {
        let Some(conn) = self.mesh.connection(host) else {
            return;
        };
        let host = host.to_owned();
        tokio::spawn(async move {
            let sent = tokio::time::timeout(
                Duration::from_secs(10),
                fleetos_mesh::request(&conn, &receipt),
            )
            .await;
            if !matches!(sent, Ok(Ok(_))) {
                eprintln!("fleetosd: receipt to {host} not sent");
            }
        });
    }

    /// A receipt from `from` for an ask this machine sent there.
    fn on_receipt(&self, from: &str, req: &Value) -> Value {
        let Some(id) = req["id"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
            return json!({ "ok": false, "reason": "bad_receipt", "message": "no id" });
        };
        let store = self.store();
        let ours = match store.message(id) {
            Ok(Some(m)) => {
                m.envelope.kind == MessageKind::Ask && m.to_endpoint.ends_with(&format!("@{from}"))
            }
            Ok(None) => false,
            Err(e) => return refusal(&store_err(e)),
        };
        if !ours {
            return json!({ "ok": false, "reason": "unknown_message", "message": id.to_string() });
        }
        // Answered and failed come as the reply or error itself, never by receipt.
        if let Some(s) = req["state"]
            .as_str()
            .and_then(|s| s.parse::<AskState>().ok())
            .filter(|s| s.is_open())
        {
            let _ = store.set_state(id, s);
        }
        if let Some(p) = req["progress"].as_str() {
            let p: String = p.chars().take(super::exchange::PROGRESS_MAX).collect();
            let _ = store.set_progress(id, &p);
        }
        json!({ "ok": true })
    }

    /// Tell the local sender that `host` refused its message.
    fn bounce(&self, host: &str, env: &Envelope, reason: &str, message: &str) {
        eprintln!("fleetosd: {host} refused {}: {reason}: {message}", env.id);
        if !matches!(env.kind, MessageKind::Ask | MessageKind::Tell) {
            return;
        }
        let Address::Endpoint { name, host: None } = &env.from else {
            return;
        };
        let err = env.error(
            env.to.clone(),
            reason,
            format!("{host} refused it: {reason}: {message}"),
        );
        if let Err(e) = self.store().insert(&err, name) {
            eprintln!("fleetosd: could not store bounce: {e}");
        }
        self.notify.notify_waiters();
    }

    /// One request from the paired host `from`, over `conn`.
    async fn on_request(self: &Arc<Self>, from: &str, conn: &Connection, req: Value) -> Value {
        match req["op"].as_str() {
            Some("control") => match self.on_control(from, conn, req).await {
                Ok(v) => json!({ "ok": true, "result": v }),
                Err(e) => {
                    self.measure_refusal(&e);
                    refusal(&e)
                }
            },
            Some("owner") => match self.on_owner(from, conn, req).await {
                Ok(v) => json!({ "ok": true, "result": v }),
                Err(e) => refusal(&e),
            },
            // A page made on a computer that joined this one (specs/pages.md R-004).
            Some("page_publish") => match self.on_page_publish(from, conn, req) {
                Ok(v) => json!({ "ok": true, "result": v }),
                Err(e) => refusal(&e),
            },
            // It logged out: forget it here too. Only a computer that joined can.
            Some("leave") => {
                let host = self.store().host(from).ok().flatten();
                if !self.proven(from, conn)
                    || host.and_then(|h| h.link).as_deref() != Some(super::owner::COMPUTER)
                {
                    return json!({ "ok": false, "reason": "unknown_host", "message": "not joined" });
                }
                match self.forget_host(from, false) {
                    Ok(_) => json!({ "ok": true }),
                    Err(e) => refusal(&e),
                }
            }
            Some("deliver") => match serde_json::from_value::<Envelope>(req["envelope"].clone()) {
                Ok(Envelope { to: Address::Kind { kind, .. }, .. }) if !kind.is_there() => unknown_agent(kind.as_str()),
                Ok(env) => match self.receive(from, env) {
                    Ok(v) => v,
                    Err(e) => {
                        self.measure_refusal(&e);
                        refusal(&e)
                    }
                },
                Err(e) => {
                    json!({ "ok": false, "reason": "bad_envelope", "message": e.to_string() })
                }
            },
            Some("peers") => {
                let kind = match req["kind"].as_str().map(|k| k.parse::<AgentKind>()) {
                    Some(Err(_)) => return unknown_agent(req["kind"].as_str().unwrap_or_default()),
                    kind => kind.and_then(Result::ok),
                };
                match self.store().endpoints(kind, req["project"].as_str()) {
                    Ok(eps) => json!({ "ok": true, "peers": eps }),
                    Err(e) => refusal(&store_err(e)),
                }
            }
            Some("notify") => match req.get("event").filter(|e| e.is_object()).cloned() {
                Some(mut event) => {
                    if let Some(w) = event.get("worker").and_then(Value::as_str) {
                        let base = w.split_once('@').map_or(w, |(n, _)| n);
                        event["worker"] = json!(format!("{base}@{from}"));
                    }
                    event["host"] = json!(from);
                    self.notify_human(event);
                    json!({ "ok": true })
                }
                None => json!({
                    "ok": false,
                    "reason": "bad_event",
                    "message": "event must be a JSON object",
                }),
            },
            Some("ping") => json!({ "ok": true }),
            Some("receipt") => self.on_receipt(from, &req),
            other => {
                json!({ "ok": false, "reason": "unknown_op", "message": format!("{other:?}") })
            }
        }
    }

    /// Whether `conn` was made with the certificate paired as `from`.
    pub(super) fn proven(&self, from: &str, conn: &Connection) -> bool {
        self.mesh.net.label_of(conn).is_some_and(|l| l == from)
    }

    /// A control call from the paired host `from`, allowed only if it was paired with
    /// `--control`. It runs as a local call would, for the caller `<endpoint>@<from>`: the host
    /// is the one the connection proved, never one the params claim. That host sees only the
    /// subtrees of its own callers: their workers, all under those, and the tasks of both.
    async fn on_control(
        self: &Arc<Self>,
        from: &str,
        conn: &Connection,
        mut req: Value,
    ) -> RpcResult {
        // Checked on every call: the label's right must not reach a connection made with a
        // certificate the label no longer has.
        if self.page.standalone() {
            return Err(RpcError::app(
                "control_not_allowed",
                "control_not_allowed: this computer is standalone, so no other one controls it \
                 (`fleetos standalone --off` there allows it again)",
            ));
        }
        let proven = self.proven(from, conn);
        let host = self.store().host(from).map_err(store_err)?;
        if !proven || !host.is_some_and(|h| h.control) {
            return Err(RpcError::app(
                "control_not_allowed",
                format!(
                    "control_not_allowed: {from} may not control workers on this host \
                     (pair it there with --control)"
                ),
            ));
        }
        let method = match req["method"].as_str().unwrap_or("") {
            crate::agent_args::SPAWN => "spawn".to_owned(),
            method => method.to_owned(),
        };
        if !CONTROL.contains(&method.as_str()) {
            return Err(RpcError::method_not_found(&method));
        }
        let mut p = req["params"].take();
        let endpoint = p["as"]
            .as_str()
            .filter(|e| !e.is_empty() && !e.contains('@'))
            .ok_or_else(|| RpcError::invalid_params("as must be an endpoint name"))?;
        let caller = format!("{endpoint}@{from}");
        p["as"] = json!(caller);

        if matches!(method.as_str(), "watch" | "result")
            && let Some(id) = p["task"].as_str().and_then(|t| t.parse().ok())
        {
            // A statement of its own, so the store is unlocked for the check.
            let task = self.store().task(id).map_err(store_err)?;
            if let Some(task) = task
                && !self.task_seen_from(&task, from)?
            {
                return Err(RpcError::app(
                    "not_supervisor",
                    format!("task {id} is supervised by {}", task.supervisor),
                ));
            }
        }
        // The limit counts that host's tasks, so apply it after leaving out the others.
        let mut limit = usize::MAX;
        if method == "tasks" {
            limit = p["limit"].as_u64().unwrap_or(50) as usize;
            p["limit"] = json!(u32::MAX);
        }
        let mut answer = self.run_control(&method, p).await?;
        if let Some(items) = answer.as_array_mut() {
            match method.as_str() {
                "status" => items.retain(|i| {
                    i["name"]
                        .as_str()
                        .is_some_and(|w| self.has_supervisor_from(w, from))
                }),
                "tasks" => {
                    *items = self.tasks_seen_from(std::mem::take(items), from)?;
                    items.drain(..items.len().saturating_sub(limit));
                }
                _ => {}
            }
        }
        Ok(answer)
    }

    /// Whether the paired host `host` may see `task`: a caller there dispatched it, or is above
    /// the worker it was given to. A caller on another host is no worker here, so it is above
    /// one only as the root of its chain. The task keeps that root, so a later worker of the
    /// same name does not show it.
    fn task_seen_from(&self, task: &fleetos_store::Task, host: &str) -> Result<bool, RpcError> {
        if supervised_from(&task.supervisor, host) {
            return Ok(true);
        }
        let root = self.store().task_root(task.id).map_err(store_err)?;
        Ok(root.is_some_and(|r| supervised_from(&r, host)))
    }

    /// The `tasks` that `host` may see, each with its worker's `depth` and `worker_supervisor`
    /// while that worker is known.
    fn tasks_seen_from(&self, tasks: Vec<Value>, host: &str) -> Result<Vec<Value>, RpcError> {
        let mut seen = Vec::new();
        for mut item in tasks {
            let task = fleetos_store::Task::deserialize(&item)
                .map_err(|e| RpcError::app("internal", e.to_string()))?;
            if !self.task_seen_from(&task, host)? {
                continue;
            }
            if let Some((depth, above)) = self.place_of(&task.worker, task.created_at) {
                item["depth"] = json!(depth);
                item["worker_supervisor"] = json!(above);
            }
            seen.push(item);
        }
        Ok(seen)
    }

    /// A control call from the socket: run it here, or on the paired host it names.
    pub(super) async fn control(self: &Arc<Self>, method: &str, mut p: Value) -> RpcResult {
        match take_host(&mut p)? {
            Some(host) => self.remote_control(&host, method, p).await,
            None => self.run_control(method, p).await,
        }
    }

    async fn run_control(self: &Arc<Self>, method: &str, p: Value) -> RpcResult {
        match method {
            "spawn" => self.spawn_started(params(p)?).await,
            "dispatch" => self.dispatch_task(params(p)?),
            "status" => self.status(params(p)?),
            "tasks" => self.tasks(params(p)?),
            "watch" => self.watch(params(p)?).await,
            "result" => self.task_result(params(p)?),
            "steer" => self.steer(params(p)?),
            "approve" => self.approve(params(p)?),
            "cancel" => self.cancel(params(p)?),
            "handover" => self.handover(params(p)?),
            "kill" => self.kill_worker(params(p)?),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    /// Run a control call on the paired host `host`. This daemon vouches for the caller, so a
    /// local endpoint must be live; the other side adds the host to its name.
    async fn remote_control(&self, host: &str, method: &str, mut p: Value) -> RpcResult {
        if p.is_null() {
            p = json!({});
        }
        match p["as"].as_str() {
            Some(HUMAN) => {}
            Some(caller) => self.check_local_caller(caller)?,
            None if READS.contains(&method) => p["as"] = json!(HUMAN),
            None => return Err(RpcError::invalid_params("as is required")),
        }
        if self.store().host(host).map_err(store_err)?.is_none() {
            return Err(RpcError::app(
                "unknown_host",
                format!("{host} is not a paired host (fleetos hosts)"),
            ));
        }
        let sent = match method {
            "spawn" if crate::agent_args::given_in(&p) => crate::agent_args::SPAWN,
            method => method,
        };
        let req = json!({ "op": "control", "method": sent, "params": p });
        // A watch blocks over there for up to MAX_WAIT_S.
        let timeout = Duration::from_secs(MAX_WAIT_S + 15);
        let mut v = self.ask_host(host, &req, timeout).await.map_err(|mut e| {
            if let Some(why) = crate::agent_args::older(&e.message, Some(host)) {
                e.message = why;
            }
            e
        })?;
        let mut answer = v["result"].take();
        qualify(method, &mut answer, host);
        Ok(answer)
    }

    /// Forward a `[notify]` event to `human@<host>` over the mesh (DESIGN.md section 9.7).
    pub(super) fn notify_remote_human(self: &Arc<Self>, host: &str, event: Value) {
        let d = self.clone();
        let host = host.to_owned();
        tokio::spawn(async move {
            let req = json!({ "op": "notify", "event": event });
            if let Err(e) = d.ask_host(&host, &req, Duration::from_secs(15)).await {
                eprintln!("fleetosd: could not notify human@{host}: {}", e.message);
            }
        });
    }

    /// Send `host` one request now and return its answer; a refusal becomes an error.
    pub(super) async fn ask_host(&self, host: &str, req: &Value, timeout: Duration) -> RpcResult {
        let conn = self
            .mesh
            .connection(host)
            .ok_or_else(|| RpcError::app("host_unreachable", format!("{host} is not connected")))?;
        let v = tokio::time::timeout(timeout, fleetos_mesh::request(&conn, req))
            .await
            .map_err(|_| RpcError::app("host_unreachable", format!("{host} did not answer")))?
            .map_err(|e| RpcError::app("host_unreachable", e.to_string()))?;
        if v["ok"] != json!(true) {
            return Err(RpcError::app(
                v["reason"].as_str().unwrap_or("refused"),
                v["message"].as_str().unwrap_or("").to_owned(),
            ));
        }
        Ok(v)
    }

    /// An envelope from a paired host, for this machine.
    fn receive(self: &Arc<Self>, from: &str, mut env: Envelope) -> RpcResult {
        let Address::Endpoint { .. } = env.from else {
            return Err(RpcError::app(
                "bad_envelope",
                "from must be an endpoint name",
            ));
        };
        env.from = env.from.with_host(Some(from));
        env.to = env.to.with_host(None);
        // A file on the sender's machine: the receiver here cannot open it.
        for r in &mut env.body.refs {
            r.remote = r.path.is_some();
        }
        if env.is_expired(OffsetDateTime::now_utc()) {
            return Err(RpcError::app(
                "expired",
                format!("message {} expired", env.id),
            ));
        }
        self.cfg
            .limits
            .check_hops(&env)
            .map_err(|e| RpcError::app("hop_limit", e.to_string()))?;
        match env.kind {
            MessageKind::Reply | MessageKind::Error => {
                let Address::Endpoint { name, .. } = &env.to else {
                    return Err(RpcError::app(
                        "bad_envelope",
                        "a reply goes to an endpoint name",
                    ));
                };
                let store = self.store();
                if store.endpoint(name).map_err(store_err)?.is_none() {
                    return Err(RpcError::app(
                        "unknown_endpoint",
                        format!("no endpoint named {name}"),
                    ));
                }
                store.insert(&env, name).map_err(store_err)?;
                drop(store);
                self.notify.notify_waiters();
                Ok(json!({ "ok": true, "to_endpoint": name }))
            }
            MessageKind::Ask | MessageKind::Tell => {
                if self.store().message(env.id).map_err(store_err)?.is_some() {
                    // Sent again after a lost ack: delivered already.
                    return Ok(json!({ "ok": true, "duplicate": true }));
                }
                let (to_endpoint, woken) = self.deliver_local(&env, None)?;
                Ok(json!({ "ok": true, "to_endpoint": to_endpoint, "woken": woken }))
            }
        }
    }

    pub(super) fn pair(self: &Arc<Self>, p: Value) -> RpcResult {
        let p: PairParams = params(p)?;
        if !valid_label(&p.label) || p.label.parse::<AgentKind>().is_ok() {
            return Err(RpcError::invalid_params(
                "a host label is lowercase letters, digits and '-', and not an agent kind",
            ));
        }
        let fp = fleetos_mesh::normalize_fingerprint(&p.fingerprint).ok_or_else(|| {
            RpcError::invalid_params("fingerprint must be 64 hex digits (fleetos hosts shows it)")
        })?;
        if fp == self.mesh.net.fingerprint() {
            return Err(RpcError::invalid_params(
                "that is this machine's own fingerprint",
            ));
        }
        let host = self
            .store()
            .pair_host(
                &p.label,
                &fp,
                p.addr.as_deref(),
                p.control,
                OffsetDateTime::now_utc(),
            )
            .map_err(|e| RpcError::app("pair_failed", e.to_string()))?;
        if let Some(link) = &p.link {
            if ![super::owner::OWNER, super::owner::COMPUTER].contains(&link.as_str()) {
                return Err(RpcError::invalid_params("link is owner or computer"));
            }
            self.store().link_host(&p.label, link).map_err(store_err)?;
        }
        {
            let mut t = self.mesh.trust.write().unwrap_or_else(|p| p.into_inner());
            t.retain(|_, l| *l != p.label);
            t.insert(fp, p.label.clone());
        }
        self.mesh.ensure_listening();
        if host.addr.is_some() {
            self.start_dialing(p.label.clone());
        }
        self.mesh.paired.notify_waiters();
        eprintln!(
            "fleetosd: paired host {}{}",
            p.label,
            if p.control {
                " (may control workers)"
            } else {
                ""
            }
        );
        to_value(host)
    }

    pub(super) fn unpair(&self, p: Value) -> RpcResult {
        let p: LabelParams = params(p)?;
        self.forget_host(&p.label, true)
    }

    fn host_event(self: &Arc<Self>, label: &str, kind: &str) {
        if let Err(e) = self.store().host_seen(label, OffsetDateTime::now_utc()) {
            eprintln!("fleetosd: could not keep when {label} was seen: {e}");
        }
        self.event(None, label, kind, json!({}));
    }

    /// Unpair `label`; with `close`, end its connection now rather than when it does.
    fn forget_host(&self, label: &str, close: bool) -> RpcResult {
        let removed = self.store().unpair_host(label).map_err(store_err)?;
        self.mesh
            .trust
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, l| l != label);
        if close
            && let Some(c) = lock(&self.mesh.conns).remove(label)
        {
            c.close(0u32.into(), b"unpaired");
        }
        Ok(json!({ "unpaired": removed }))
    }

    pub(super) fn hosts(&self) -> RpcResult {
        let hosts = self.store().hosts().map_err(store_err)?;
        let list: Vec<Value> = hosts
            .into_iter()
            .map(|h| {
                let connected = self.mesh.connection(&h.label).is_some();
                let queued = self.store().outbox(&h.label).map(|q| q.len()).unwrap_or(0);
                json!({
                    "label": h.label, "fingerprint": h.fingerprint, "addr": h.addr,
                    "control": h.control, "link": h.link, "seen_at": h.seen_at,
                    "paired_at": h.paired_at.unix_timestamp(), "connected": connected, "queued": queued,
                })
            })
            .collect();
        let listen = if self.mesh.listening.load(Ordering::SeqCst) {
            self.mesh.net.local_addr().ok().map(|a| a.to_string())
        } else {
            None
        };
        Ok(json!({
            "fingerprint": self.mesh.net.fingerprint(),
            "listen": listen,
            // It starts to listen when the first host is paired.
            "listens": self.mesh.listen.is_some(),
            "hosts": list,
        }))
    }

    /// Live endpoints on a paired host.
    pub(super) async fn remote_peers(
        &self,
        host: &str,
        kind: Option<AgentKind>,
        project: Option<&str>,
    ) -> RpcResult {
        let req = json!({ "op": "peers", "kind": kind, "project": project });
        let v = self.ask_host(host, &req, Duration::from_secs(15)).await?;
        let mut peers = v["peers"].as_array().cloned().unwrap_or_default();
        for p in &mut peers {
            if let Some(name) = p["name"].as_str() {
                p["address"] = json!(format!("{name}@{host}"));
            }
        }
        Ok(Value::Array(peers))
    }
}

#[cfg(test)]
mod tests {
    use super::valid_label;

    #[test]
    fn host_labels() {
        for ok in ["vps", "mac-mini", "h2"] {
            assert!(valid_label(ok), "{ok}");
        }
        for bad in ["", "VPS", "a.b", "a@b", "-x", "a b"] {
            assert!(!valid_label(bad), "{bad}");
        }
    }
}
