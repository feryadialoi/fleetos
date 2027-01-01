use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::agent_args;
use crate::config::Config;
use crate::paths::Paths;
use crate::restart;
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
    /// fleetosd is not running and would not start; carries why, from the config or its log.
    #[error("fleetosd cannot start: {0}")]
    Start(String),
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
    /// Call this computer, which joined this one, instead (specs/console-access.md).
    host: Option<String>,
}

impl Client {
    pub fn new(paths: Paths) -> Self {
        Client { paths, host: None }
    }

    /// The same calls, made on the joined computer `host` as its person.
    pub fn on(&self, host: &str) -> Client {
        Client { paths: self.paths.clone(), host: Some(host.to_owned()) }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let mut conn = Conn::open(&self.paths).await?;
        let method = match method {
            "spawn" if agent_args::given_in(&params) => agent_args::SPAWN,
            method => method,
        };
        let answer = match &self.host {
            None => conn.call(method, params).await,
            Some(host) => {
                let there = json!({ "as": "human", "host": host, "method": method, "params": params });
                conn.call("remote", there).await
            }
        };
        answer.map_err(|e| match e {
            ClientError::Rpc(mut e) => {
                if let Some(why) = agent_args::older(&e.message, self.host.as_deref()) {
                    e.message = why;
                }
                ClientError::Rpc(e)
            }
            e => e,
        })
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
/// While a restart is under way (`restart.lock` held) it waits for the restart to start the
/// daemon, up to `[daemon] restart_wait_s`, instead of starting one with its own environment
/// (specs/restart-environment.md).
pub async fn ensure_running(paths: &Paths, exe: &Path) -> Result<(), ClientError> {
    let client = Client::new(paths.clone());
    if client.call("ping", Value::Null).await.is_ok() {
        return Ok(());
    }
    paths.ensure_home()?;
    // A config the daemon cannot read stops it at once; say so here, where the caller (an
    // agent's MCP call) sees it, instead of a refused connection with the reason in the log.
    let daemon = Config::load(&paths.config())
        .map(|c| c.daemon)
        .map_err(ClientError::Start)?;
    restart::wait_for_restarter(paths, Duration::from_secs(daemon.restart_wait_s)).await;
    if client.call("ping", Value::Null).await.is_ok() {
        return Ok(());
    }
    start(paths, exe, daemon.idle_exit_s, Env::Autostart).await
}

/// Start the daemon of a restart, as the command that holds `restart.lock`. `previous` is what
/// the daemon it stopped recorded: the new one gets that `PATH` and `TZ`, or, with `None`, this
/// process's own.
pub async fn start_restarted(
    paths: &Paths,
    exe: &Path,
    previous: Option<&restart::Recorded>,
    _held: &restart::Restarting,
) -> Result<(), ClientError> {
    let idle_exit_s = Config::load(&paths.config())
        .map(|c| c.daemon.idle_exit_s)
        .map_err(ClientError::Start)?;
    let env = previous.map_or(Env::Own, Env::Previous);
    start(paths, exe, idle_exit_s, env).await
}

/// Where a new daemon's `PATH` and `TZ` come from.
enum Env<'a> {
    /// No daemon before it: this process's, with the login shell's `PATH` entries it lacks.
    Autostart,
    /// A restart that does not know the previous daemon's: this process's.
    Own,
    /// A restart: the previous daemon's, including a `TZ` that was not set.
    Previous(&'a restart::Recorded),
}

async fn start(
    paths: &Paths,
    exe: &Path,
    idle_exit_s: u64,
    env: Env<'_>,
) -> Result<(), ClientError> {
    let client = Client::new(paths.clone());
    let fuller_path = match env {
        Env::Autostart => tokio::task::spawn_blocking(restart::login_shell_path)
            .await
            .ok()
            .flatten()
            .map(|login| restart::merge_path(&std::env::var("PATH").unwrap_or_default(), &login)),
        _ => None,
    };
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())?;
    let log_from = log.metadata().map(|m| m.len()).unwrap_or(0);
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(exe);
        cmd.arg("daemon");
        if idle_exit_s > 0 {
            cmd.arg("--idle-exit").arg(idle_exit_s.to_string());
        }
        match env {
            Env::Previous(was) => {
                for (key, value) in [("PATH", &was.path), ("TZ", &was.tz)] {
                    match value {
                        Some(v) => cmd.env(key, v),
                        None => cmd.env_remove(key),
                    };
                }
            }
            Env::Autostart | Env::Own => {
                if let Some(path) = &fuller_path {
                    cmd.env("PATH", path);
                }
            }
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
    // What the daemon wrote while it tried tells more than the refused connection.
    let said = std::fs::read(paths.log())
        .ok()
        .and_then(|b| b.get(usize::try_from(log_from).ok()?..).map(<[u8]>::to_vec))
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .filter(|s| !s.is_empty());
    Err(match (said, last) {
        (Some(said), _) => ClientError::Start(format!("{said} (from {})", paths.log().display())),
        (None, Some(e)) => e,
        (None, None) => ClientError::Protocol("fleetosd did not start".into()),
    })
}
