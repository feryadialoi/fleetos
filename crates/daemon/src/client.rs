use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::config::{Config, DaemonConfig};
use crate::paths::Paths;
use crate::rpc::RpcError;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot reach fleetosd at {path}: {source}")]
    Connect {
        path: String,
        source: std::io::Error,
    },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Rpc(#[from] RpcError),
    #[error("bad response from fleetosd: {0}")]
    Protocol(String),
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct Conn {
    lines: tokio::io::Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
}

impl Conn {
    async fn open(paths: &Paths) -> Result<Self, ClientError> {
        let sock = paths.socket();
        let stream = UnixStream::connect(&sock)
            .await
            .map_err(|source| ClientError::Connect {
                path: sock.display().to_string(),
                source,
            })?;
        let (read, write) = stream.into_split();
        Ok(Conn {
            lines: BufReader::new(read).lines(),
            write,
        })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut buf = serde_json::to_vec(&req).map_err(|e| ClientError::Protocol(e.to_string()))?;
        buf.push(b'\n');
        self.write.write_all(&buf).await?;
        let line = self
            .lines
            .next_line()
            .await?
            .ok_or_else(|| ClientError::Protocol("fleetosd closed the connection".into()))?;
        let mut resp: Value =
            serde_json::from_str(&line).map_err(|e| ClientError::Protocol(e.to_string()))?;
        if let Some(err) = resp.get_mut("error").filter(|e| !e.is_null()) {
            let err: RpcError = serde_json::from_value(err.take())
                .map_err(|e| ClientError::Protocol(e.to_string()))?;
            return Err(err.into());
        }
        Ok(resp
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null))
    }
}

/// Stateless client: one connection per call, so calls never queue behind a long `wait`.
#[derive(Debug, Clone)]
pub struct Client {
    paths: Paths,
}

impl Client {
    pub fn new(paths: Paths) -> Self {
        Client { paths }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        Conn::open(&self.paths).await?.call(method, params).await
    }
}

/// A registered endpoint. The endpoint stays live while this value (its connection) exists.
pub struct Presence {
    /// Holds the connection open and reads it until fleetosd closes it.
    watch: tokio::task::JoinHandle<()>,
    closed: Option<tokio::sync::oneshot::Receiver<()>>,
    pub endpoint: Value,
    pub name: String,
}

impl Presence {
    /// Resolves when fleetosd closes the connection (it stopped or restarted). Only the first
    /// caller gets it.
    pub fn take_closed(&mut self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.closed.take()
    }

    /// Whether someone already took [`Presence::take_closed`].
    pub fn is_watched(&self) -> bool {
        self.closed.is_none()
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        // Ends the connection, which tells fleetosd this endpoint went away.
        self.watch.abort();
    }
}

impl Presence {
    pub async fn register(paths: &Paths, params: Value) -> Result<Self, ClientError> {
        let mut conn = Conn::open(paths).await?;
        let endpoint = conn.call("register", params).await?;
        let name = endpoint
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ClientError::Protocol("register returned no name".into()))?
            .to_owned();
        let (tx, closed) = tokio::sync::oneshot::channel();
        let watch = tokio::spawn(async move {
            // Own the whole connection: dropping its write half would close it for fleetosd.
            let mut conn = conn;
            // fleetosd sends nothing more on this connection; the read ends when it goes away.
            while let Ok(Some(_)) = conn.lines.next_line().await {}
            let _ = tx.send(());
        });
        Ok(Presence {
            watch,
            closed: Some(closed),
            endpoint,
            name,
        })
    }
}

/// Make sure a daemon answers on the socket, starting `exe daemon` in the background if not.
pub async fn ensure_running(paths: &Paths, exe: &Path) -> Result<(), ClientError> {
    let client = Client::new(paths.clone());
    if client.call("ping", Value::Null).await.is_ok() {
        return Ok(());
    }
    paths.ensure_home()?;
    let idle_exit_s = Config::load(&paths.config())
        .map(|c| c.daemon.idle_exit_s)
        .unwrap_or_else(|_| DaemonConfig::default().idle_exit_s);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())?;
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(exe);
        cmd.arg("daemon");
        if idle_exit_s > 0 {
            cmd.arg("--idle-exit").arg(idle_exit_s.to_string());
        }
        cmd.env("FLEETOS_HOME", &paths.home)
            // Whoever starts it, the daemon and what it runs are no worker.
            .env_remove("FLEETOS_WORKER")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            // Own process group, so the agent's Ctrl-C does not take the daemon down with it.
            .process_group(0);
        let mut daemon = cmd.spawn()?;
        // Reap it when it exits, or it stays a zombie for as long as this process runs, and
        // anything waiting for its pid to go (a restart) waits until then.
        std::thread::spawn(move || {
            let _ = daemon.wait();
        });
    }
    let mut last = None;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        match client.call("ping", Value::Null).await {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| ClientError::Protocol("fleetosd did not start".into())))
}
