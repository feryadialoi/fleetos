//! The sessions a person opened in their own terminal and the holder keeps (specs/held-sessions.md):
//! what the page shows of them, and joining one from the page, `fleetos attach` or a joined
//! computer. The holder tells each change, so nothing is asked again by a timer. fleetosd keeps no
//! session itself: when it stops, every one goes on, and it reads them again when it starts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};

use fleetos_holder::client::{self, Client, Place};
use fleetos_holder::proto::{self, Frames, Seen};
use fleetos_proto::agent;
use fleetos_workers::terminal::drawing;
use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use super::control::HUMAN;
use super::terminal::{AttachParams, KEYS, SIZE};
use super::{Daemon, RpcResult, owner};
use crate::lineage;
use crate::rpc::RpcError;

/// How the page names a session that is no endpoint, and says that it means the session.
pub(super) const HELD: &str = "held:";

#[derive(Default)]
pub(super) struct Holders {
    /// What each holder told last.
    told: HashMap<PathBuf, Vec<Seen>>,
    /// Held so that it goes on.
    watcher: Option<notify::RecommendedWatcher>,
}

/// A session a viewer has joined.
pub(super) struct Joined {
    client: Client,
}

/// A program by the agent it is: its id and name, when FleetOS knows it.
fn agent_of(program: &str) -> Option<(String, String)> {
    let is = |run: &str| run.rsplit('/').next() == Some(program);
    let known = fleetos_proto::AgentKind::all().into_iter().map(|k| (k.as_str(), k.agent()));
    known.chain(agent::more()).find(|(_, a)| is(&a.run)).map(|(id, a)| (id.to_owned(), a.name.clone()))
}

impl Daemon {
    /// Follow the holders of this computer: those that listen, and each that starts later.
    pub(super) fn follow_held(self: &Arc<Self>) {
        let dir = self.home.join("held");
        let made = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)
        };
        let watcher = made.map_err(notify::Error::io).and_then(|()| self.watch_holders(&dir));
        let watcher = watcher.map_err(|e| eprintln!("fleetosd: {}: {e}", dir.display())).ok();
        self.holders().watcher = watcher;
        self.find_holders();
    }

    fn holders(&self) -> std::sync::MutexGuard<'_, Holders> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watch_holders(self: &Arc<Self>, dir: &Path) -> notify::Result<notify::RecommendedWatcher> {
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();
        let mut watcher = notify::recommended_watcher(move |got: notify::Result<notify::Event>| {
            if got.is_ok_and(|e| !matches!(e.kind, EventKind::Access(_) | EventKind::Remove(_))) {
                let _ = tx.send(());
            }
        })?;
        watcher.watch(dir, RecursiveMode::NonRecursive)?;
        let d = Arc::downgrade(self);
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                while rx.try_recv().is_ok() {}
                let Some(d) = d.upgrade() else { return };
                d.find_holders();
            }
        });
        Ok(watcher)
    }

    /// Listen to every holder that is not listened to yet.
    fn find_holders(self: &Arc<Self>) {
        let place = Place { dir: self.home.join("held"), build: String::new() };
        for socket in place.sockets() {
            if self.holders().told.contains_key(&socket) {
                continue;
            }
            self.holders().told.insert(socket.clone(), Vec::new());
            let d = Arc::downgrade(self);
            tokio::spawn(async move {
                let at = socket.clone();
                let client = tokio::task::spawn_blocking(move || watch(&at)).await;
                if let Ok(Ok(client)) = client
                    && let Ok((frames, mut stream)) = halves(client)
                {
                    let mut frames = frames;
                    while let Some((kind, data)) = next(&mut frames, &mut stream).await {
                        let (Some(d), proto::CHANGED) = (d.upgrade(), kind) else { continue };
                        if let Some(all) = proto::decode_seen(&data) {
                            d.held_told(&socket, all);
                        }
                    }
                }
                // It ended with its last session, or nobody listens on what a crash left behind.
                if let Some(d) = d.upgrade() {
                    let had = d.holders().told.remove(&socket);
                    if had.is_some_and(|h| !h.is_empty()) {
                        d.event(None, HUMAN, "held_changed", json!({}));
                    }
                }
            });
        }
    }

    fn held_told(self: &Arc<Self>, socket: &Path, all: Vec<Seen>) {
        // An agent that says itself whether it works is not asked whether it writes.
        let telling = self.endpoints_held();
        let shown = |list: &[Seen]| -> Vec<Seen> {
            let mut list = list.to_vec();
            for s in list.iter_mut().filter(|s| telling.contains_key(&s.runner)) {
                (s.writing, s.at) = (false, 0);
            }
            list
        };
        let new = shown(&all);
        let old = self.holders().told.insert(socket.to_owned(), all);
        if old.is_none_or(|o| shown(&o) != new) {
            self.event(None, HUMAN, "held_changed", json!({}));
        }
    }

    fn held_now(&self) -> Vec<Seen> {
        self.holders().told.values().flatten().cloned().collect()
    }

    /// Whether a held session goes on with the agent's session `id`, as its program reported it.
    pub(super) fn held_with(&self, id: &str) -> bool {
        self.held_now().iter().filter_map(|s| s.report.as_ref()).any(|r| r.resume.split_whitespace().any(|w| w == id))
    }

    /// The endpoint of each held session, by the process FleetOS gave its program: the registered
    /// agent that is nearest under it, as an agent may start others.
    fn endpoints_held(&self) -> HashMap<u32, String> {
        let mut best: HashMap<u32, (usize, String)> = HashMap::new();
        let runners: Vec<u32> = self.held_now().iter().map(|s| s.runner).collect();
        for (name, pids) in self.nudges.chains() {
            // Above this process is only who started it.
            let above = pids.iter().take_while(|p| **p != std::process::id());
            for (far, pid) in above.enumerate().skip(lineage::MCP_LEVEL).filter(|(_, p)| runners.contains(p)) {
                if best.get(pid).is_none_or(|(f, _)| far < *f) {
                    best.insert(*pid, (far, name.clone()));
                }
            }
        }
        best.into_iter().map(|(pid, (_, name))| (pid, name)).collect()
    }

    /// Whether the process `peer` runs in a session that is held: an agent's, not the person's.
    pub(super) fn under_held(&self, peer: Option<u32>) -> bool {
        let held = self.held_now();
        if held.is_empty() {
            return false;
        }
        let chain = peer.and_then(lineage::chain_of).map(|(c, _)| c).unwrap_or_default();
        chain.iter().take_while(|p| **p != std::process::id()).any(|p| held.iter().any(|s| s.runner == *p))
    }

    /// The held session that `name` means: its own name, or that of its agent's endpoint.
    pub(super) fn held_named(&self, name: &str) -> Option<String> {
        if let Some(own) = name.strip_prefix(HELD) {
            return Some(own.to_owned());
        }
        if self.workers().contains_key(name) {
            return None;
        }
        let ends = self.endpoints_held();
        let held = self.held_now();
        let of = |s: &&Seen| s.session.name == name || ends.get(&s.runner).is_some_and(|e| e == name);
        held.iter().find(of).map(|s| s.session.name.clone())
    }

    /// Every held session here, for the person's page.
    pub(super) fn held_list(&self, p: &Value) -> RpcResult {
        if p["as"] != json!(HUMAN) {
            return Err(RpcError::app("human_only", "only the human sees the sessions they opened"));
        }
        let ends = self.endpoints_held();
        let mut all = self.held_now();
        all.sort_by(|a, b| (a.session.since, &a.session.name).cmp(&(b.session.since, &b.session.name)));
        let rows = all.into_iter().map(|s| {
            let program = s.session.program.rsplit('/').next().unwrap_or_default().to_owned();
            let agent = agent_of(&program);
            json!({
                "name": s.session.name, "program": program,
                "kind": agent.as_ref().map(|a| &a.0), "called": agent.as_ref().map(|a| &a.1),
                "cwd": s.session.cwd, "since": s.session.since * 1000, "window": s.session.window,
                "viewers": s.session.viewers, "writing": s.writing, "at": s.at,
                "endpoint": ends.get(&s.runner),
                "says": s.report.as_ref().map(|r| json!({
                    "state": r.state, "title": r.title, "message": r.message, "resume": r.resume,
                    "at": r.at, "answered": r.answered,
                })),
            })
        });
        Ok(rows.collect())
    }

    /// Join the held session `name` as a viewer of this size.
    pub(super) async fn join_held(&self, name: String, p: &AttachParams) -> Result<Joined, RpcError> {
        // In words of our own: they are shown in the person's window.
        let place = match p.from.as_deref() {
            Some("page") => "the web page",
            _ => "another terminal",
        };
        let join = proto::Join { name: name.clone(), place: place.into(), rows: p.rows.max(1), cols: p.cols.max(1) };
        let dir = Place { dir: self.home.join("held"), build: String::new() };
        let gone = || RpcError::app("unknown_session", format!("the session {name} has ended"));
        let joined = tokio::task::spawn_blocking(move || {
            let (all, silent) = client::sessions(&dir);
            let Some((socket, _)) = all.into_iter().find(|(_, s)| s.name == join.name) else {
                return Err(silent.first().map(|(_, e)| e.to_string()));
            };
            let mut client = Client::connect(&socket).map_err(|e| Some(e.to_string()))?;
            match client.ask(proto::JOIN, &join.encode()) {
                Ok((proto::STARTED, _)) => Ok(Joined { client }),
                Ok((_, why)) => Err(Some(String::from_utf8_lossy(&why).into_owned())),
                Err(e) => Err(Some(e.to_string())),
            }
        });
        joined.await.map_err(|e| RpcError::app("not_joined", e.to_string()))?.map_err(|why| match why {
            Some(why) => RpcError::app("not_joined", format!("{name} cannot be joined: {why}")),
            None => gone(),
        })
    }

    /// Carry a viewer of a held session until either side ends it, in the frames of a terminal
    /// worker (terminal.rs). The screen is drawn here from what the holder kept, so a viewer gets
    /// one screen and not a megabyte, and no question the program asked long ago.
    pub(super) async fn carry_held(
        &self,
        joined: Joined,
        mut read: impl AsyncRead + Unpin,
        mut write: impl AsyncWrite + Unpin,
    ) -> std::io::Result<()> {
        let (mut frames, stream) = halves(joined.client)?;
        let (mut from, mut to) = stream.into_split();
        let shown = async {
            let mut screen = vt100::Parser::new(24, 80, 0);
            let mut repeats = fleetos_holder::repeat::Repeats::default();
            let mut drawn = false;
            loop {
                let Some((kind, data)) = next(&mut frames, &mut from).await else {
                    // Without the word that it ended: the holder let this viewer go, or stopped.
                    let why = b"The connection to this session was lost. Join it again to go on.";
                    return write.write_all(&frame(owner::WHY, why)).await;
                };
                match kind {
                    proto::SIZED => {
                        let Some((rows, cols)) = proto::size_of(&data) else { continue };
                        screen.screen_mut().set_size(rows, cols);
                        if !drawn {
                            continue;
                        }
                    }
                    proto::REPLAY => {
                        screen = {
                            let (rows, cols) = screen.screen().size();
                            vt100::Parser::new(rows, cols, 0)
                        };
                        screen.process(&repeats.expand(&data));
                        drawn = true;
                    }
                    proto::OUTPUT => {
                        screen.process(&repeats.expand(&data));
                        write.write_all(&frame(0, &data)).await?;
                        continue;
                    }
                    proto::ENDED => return Ok(()),
                    _ => continue,
                }
                let (rows, cols) = screen.screen().size();
                write.write_all(&frame(1, &proto::size(rows, cols))).await?;
                write.write_all(&frame(0, &drawing(screen.screen()))).await?;
            }
        };
        let typed = async {
            let mut head = [0u8; 3];
            while read.read_exact(&mut head).await.is_ok() {
                let mut data = vec![0u8; u16::from_be_bytes([head[1], head[2]]) as usize];
                if read.read_exact(&mut data).await.is_err() {
                    break;
                }
                let kind = match head[0] {
                    KEYS => proto::INPUT,
                    SIZE if data.len() == 4 => proto::SIZE,
                    _ => continue,
                };
                if to.write_all(&proto::frame(kind, &data)).await.is_err() {
                    // Its end comes with the reason on the other half.
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            done = shown => done,
            () = typed => Ok(()),
        }
    }
}

/// A frame to a viewer: kind, a 4-byte length, the data.
fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    proto::frame(kind, data)
}

/// Connect to a holder and ask to be told of every change.
fn watch(socket: &Path) -> std::io::Result<Client> {
    let mut client = Client::connect(socket)?;
    client.send(proto::WATCH, b"")?;
    Ok(client)
}

/// The rest of a connection that was opened before, for the runtime.
fn halves(client: Client) -> std::io::Result<(Frames, UnixStream)> {
    client.stream.set_nonblocking(true)?;
    Ok((client.frames, UnixStream::from_std(client.stream)?))
}

/// The next frame; none when the other end is gone. Nothing is lost when it is dropped early.
async fn next(frames: &mut Frames, from: &mut (impl AsyncRead + Unpin)) -> Option<(u8, Vec<u8>)> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if let Some((kind, data)) = frames.take().ok()? {
            return Some((kind, data.to_vec()));
        }
        match from.read(&mut buf).await {
            Ok(n @ 1..) => frames.push(&buf[..n]),
            _ => return None,
        }
    }
}
