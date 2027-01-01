//! What `fleetos login` makes between two daemons (specs/console-access.md): the signed-in owner
//! of the host a computer joined acts there as its person, and that host's page keeps its
//! sessions here.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use fleetos_mesh::{Connection, Open};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::control::HUMAN;
use super::{Daemon, MAX_WAIT_S, RpcResult, store_err};
use crate::rpc::{Request, RpcError};

/// The link of a host whose signed-in owner acts here as the person.
pub(super) const OWNER: &str = "owner";
/// The link of a computer that joined this one, whose work its owner sees here.
pub(super) const COMPUTER: &str = "computer";

/// What the owner may call on a joined computer: what the console calls. Pairing, login and
/// standalone are not among them: who controls a computer is decided on that computer.
const CALLS: &[&str] = &[
    "approvals", "approve", "asks", "cancel", "changes", "computer", "dispatch", "events", "files", "handle", "handled", "held",
    "kill", "limits", "github_connect", "model", "models", "peers", "plan", "result", "resume", "rewind", "schedule", "screen", "script_run", "scripts",
    "search", "settings", "send", "sessions", "ship", "spawn", crate::agent_args::SPAWN, "stats", "status", "steer", "talk", "tasks", "trigger", "usage", "watch",
];

/// How long a browser stays signed in.
const SESSION: time::Duration = time::Duration::days(30);

pub(super) fn human_only(caller: &str) -> Result<(), RpcError> {
    if caller == HUMAN {
        return Ok(());
    }
    Err(RpcError::app("human_only", "only the human calls this"))
}

#[derive(Deserialize)]
pub(super) struct RemoteParams {
    #[serde(rename = "as")]
    caller: String,
    host: String,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum SessionOp {
    /// `sub` signed in as `email`: keep the session with this token hash.
    Add { hash: String, email: String, sub: String },
    Get { hash: String },
    End { hash: String },
    EndAll,
}

#[derive(Deserialize)]
pub(super) struct SessionParams {
    #[serde(rename = "as")]
    caller: String,
    #[serde(flatten)]
    op: SessionOp,
}

/// How long a joined computer has to open a terminal.
const OPEN_WITHIN: Duration = Duration::from_secs(10);
/// Kind of the frame that says why a terminal closes.
pub(super) const WHY: u8 = 2;

/// Carry the terminal of a worker on a joined computer between it and the viewer here, until
/// either side ends it. Whole frames, so that the last one can say that the connection was lost.
pub(super) async fn relay(
    stream: Open,
    mut keys: impl AsyncRead + Unpin,
    mut screen: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let Open { mut send, mut recv } = stream;
    let shown = async {
        loop {
            let mut frame = vec![0u8; 5];
            match recv.read_exact(&mut frame).await {
                Ok(_) => {}
                // It ended there, in good order.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(_) => break,
            }
            let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
            if len > fleetos_mesh::MAX_FRAME {
                break;
            }
            frame.resize(5 + len, 0);
            if recv.read_exact(&mut frame[5..]).await.is_err() {
                break;
            }
            screen.write_all(&frame).await?;
        }
        let why = b"The connection to that computer was lost. The agent keeps running there.";
        let mut frame = vec![WHY];
        frame.extend((why.len() as u32).to_be_bytes());
        frame.extend(why);
        screen.write_all(&frame).await
    };
    tokio::select! {
        done = shown => done,
        // The viewer went away: dropping the stream detaches there.
        _ = tokio::io::copy(&mut keys, &mut send) => Ok(()),
    }
}

impl Daemon {
    /// This computer's time zone, which its schedules run in, and the version of its FleetOS.
    pub(super) fn computer(&self) -> RpcResult {
        Ok(json!({ "zone": (self.clock)().offset().whole_minutes(), "version": crate::VERSION.get() }))
    }

    /// Connect anew to the host this computer joined: its page reads this computer again then.
    pub(super) fn redial_owner(&self) {
        for h in self.store().hosts().unwrap_or_default() {
            if h.link.as_deref() == Some(OWNER)
                && let Some(conn) = self.mesh.connection(&h.label)
            {
                conn.close(0u32.into(), b"standalone changed");
            }
        }
    }

    /// `fleetos logout`: tell the host this computer joined, then forget it.
    pub(super) async fn leave(&self, label: &str) -> RpcResult {
        let host = self.store().host(label).map_err(store_err)?;
        if host.and_then(|h| h.link).as_deref() != Some(OWNER) {
            return Err(RpcError::app("unknown_host", format!("this computer did not join {label}")));
        }
        let told = self.ask_host(label, &json!({ "op": "leave" }), Duration::from_secs(5)).await;
        self.unpair(json!({ "label": label }))?;
        Ok(json!({ "left": label, "told": told.is_ok() }))
    }

    /// Refuse a host that is not a computer that joined this one.
    fn is_joined(&self, label: &str) -> Result<(), RpcError> {
        let host = self.store().host(label).map_err(store_err)?;
        if host.and_then(|h| h.link).as_deref() == Some(COMPUTER) {
            return Ok(());
        }
        Err(RpcError::app("unknown_host", format!("{label} is not a computer that joined this one")))
    }

    /// Open the terminal of a worker on the joined computer `params.host`. Who may was checked
    /// with the caller's process (identity.rs): the person only.
    pub(super) async fn remote_terminal(&self, params: &Value) -> Result<Open, RpcError> {
        let req = json!({ "op": "terminal", "worker": params["worker"], "rows": params["rows"], "cols": params["cols"], "from": params["from"] });
        self.open_on(params["host"].as_str().unwrap_or(""), &req).await
    }

    /// Open a stream to the joined computer `label` with `req`, which names what to carry.
    pub(super) async fn open_on(&self, label: &str, req: &Value) -> Result<Open, RpcError> {
        self.is_joined(label)?;
        let lost = |why: String| RpcError::app("host_unreachable", why);
        let conn = self.mesh.connection(label).ok_or_else(|| lost(format!("{label} is not connected")))?;
        let (answer, stream) = tokio::time::timeout(OPEN_WITHIN, fleetos_mesh::open(&conn, req))
            .await
            .map_err(|_| lost(format!("{label} did not answer")))?
            .map_err(|e| lost(e.to_string()))?;
        if answer["ok"] != json!(true) {
            return Err(RpcError::app(
                answer["reason"].as_str().unwrap_or("refused"),
                answer["message"].as_str().unwrap_or("it was refused").to_owned(),
            ));
        }
        Ok(stream)
    }

    /// The owner signed in at `from` opens a worker's terminal here.
    pub(super) async fn on_terminal(self: &Arc<Self>, from: &str, conn: &Connection, req: Value, stream: Open) {
        // The browser of an agent has its own frames (browser.rs).
        if req["op"] == json!("browser") {
            return self.on_browser(from, conn, req, stream).await;
        }
        let Open { mut send, recv } = stream;
        // Only these: the pane and server of a Rex are this computer's own to name.
        let wanted = json!({ "worker": req["worker"], "rows": req["rows"], "cols": req["cols"], "from": req["from"] });
        let got = if req["op"] == json!("terminal") {
            match self.owner_may(from, conn) {
                Ok(()) => self.attach_target(wanted).await,
                Err(e) => Err(e),
            }
        } else {
            Err(RpcError::method_not_found(req["op"].as_str().unwrap_or("")))
        };
        let answer = got.as_ref().map_or_else(super::mesh::refusal, |_| json!({ "ok": true }));
        if send.write_all(format!("{answer}\n").as_bytes()).await.is_err() {
            return;
        }
        if let Ok((target, p)) = got {
            // Their keys are a person's, as typed in a terminal of this computer.
            let _ = self.attached(target, p, true, recv, send).await;
        }
    }

    /// Whether the owner signed in at `from` acts here now. Checked on every call, as for a host
    /// paired with `--control`.
    pub(super) fn owner_may(&self, from: &str, conn: &Connection) -> Result<(), RpcError> {
        let refuse = |why: String| {
            Err(RpcError::app("control_not_allowed", format!("control_not_allowed: {why}")))
        };
        if self.page.standalone() {
            return refuse("this computer is standalone, so no other one controls it".into());
        }
        let host = self.store().host(from).map_err(store_err)?;
        if !self.proven(from, conn) || host.and_then(|h| h.link).as_deref() != Some(OWNER) {
            return refuse(format!("this computer did not join {from} (fleetos login)"));
        }
        Ok(())
    }

    /// Call `method` as the person on a computer that joined this one.
    pub(super) async fn remote(&self, p: RemoteParams) -> RpcResult {
        human_only(&p.caller)?;
        self.is_joined(&p.host)?;
        let req = json!({ "op": "owner", "method": p.method, "params": p.params });
        // The events feed blocks over there for up to MAX_WAIT_S.
        let timeout = Duration::from_secs(MAX_WAIT_S + 15);
        let mut v = self.ask_host(&p.host, &req, timeout).await?;
        Ok(v["result"].take())
    }

    /// A call by the owner signed in at `from`. Boxed, because a call made here can itself start
    /// a connection that answers such calls.
    pub(super) fn on_owner<'a>(
        self: &'a Arc<Self>,
        from: &'a str,
        conn: &'a Connection,
        mut req: Value,
    ) -> Pin<Box<dyn Future<Output = RpcResult> + Send + 'a>> {
        Box::pin(async move {
            self.owner_may(from, conn)?;
            let method = req["method"].as_str().unwrap_or("").to_owned();
            if !CALLS.contains(&method.as_str()) {
                return Err(RpcError::method_not_found(&method));
            }
            let mut params = req["params"].take();
            if params.is_null() {
                params = json!({});
            }
            let Some(p) = params.as_object_mut() else {
                return Err(RpcError::invalid_params("params must be an object"));
            };
            // For this computer only: no going on from here to one paired with it.
            p.remove("host");
            p.insert("as".into(), json!(HUMAN));
            let call = Request { id: Value::Null, method, params };
            self.dispatch(call, &mut None).await
        })
    }

    /// The sessions of the console page with a sign-in. Only the hash of a token is kept.
    pub(super) fn web_session(&self, p: SessionParams) -> RpcResult {
        human_only(&p.caller)?;
        let now = OffsetDateTime::now_utc();
        let store = self.store();
        match p.op {
            SessionOp::Add { hash, email, sub } => {
                // A person is their `sub`: an address given to someone else later is not them.
                if !store.web_owner(&email, &sub).map_err(store_err)? {
                    return Err(RpcError::app(
                        "another_person",
                        format!("{email} signed in before with another Google account"),
                    ));
                }
                let until = now + SESSION;
                store.web_session_add(&hash, &email, now, until).map_err(store_err)?;
                Ok(json!({ "expires": until.unix_timestamp() }))
            }
            SessionOp::Get { hash } => {
                let got = store.web_session(&hash, now).map_err(store_err)?;
                Ok(got.map_or(Value::Null, |(email, until)| {
                    json!({ "email": email, "expires": until.unix_timestamp() })
                }))
            }
            SessionOp::End { hash } => {
                Ok(json!({ "ended": store.web_session_end(Some(&hash)).map_err(store_err)? }))
            }
            SessionOp::EndAll => {
                Ok(json!({ "ended": store.web_session_end(None).map_err(store_err)? }))
            }
        }
    }
}
