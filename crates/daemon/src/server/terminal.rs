//! Terminal workers (fleetos_workers::terminal): attaching to one, reading its screen, and the
//! route its hooks take back to its driver.
//!
//! Attach starts as one JSON-RPC request on a connection, `attach {worker, rows, cols}`, and
//! its one response. After a successful response the connection carries the terminal as frames
//! both ways. From fleetosd, `[kind u8][len u32 big-endian][data]`: kind 0 bytes the agent
//! wrote, kind 1 the size of its screen (`rows u16`, `cols u16`), sent first and whenever it
//! changes, each followed by a redraw, kind 2 why it closes, when it is on a joined computer whose
//! connection was lost. To fleetosd, `[kind u8][len u16 big-endian][data]`:
//! kind 0 keys, kind 1 this viewer's new size. Closing it detaches; the agent keeps running.

use std::sync::Arc;

use fleetos_workers::terminal::{Out, Terminal};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{Daemon, RpcResult, params};
use crate::rpc::RpcError;

/// Frame kinds from an attached client.
pub(super) const KEYS: u8 = 0;
pub(super) const SIZE: u8 = 1;

#[derive(Deserialize)]
struct HookParams {
    worker: String,
    event: String,
    #[serde(default)]
    input: Value,
}

#[derive(Deserialize)]
struct WorkerParams {
    worker: String,
}

#[derive(Deserialize)]
pub(super) struct AttachParams {
    /// A worker, or a session the holder keeps (held.rs).
    worker: String,
    pub(super) rows: u16,
    pub(super) cols: u16,
    /// Where the viewer is: `page` for the web page, else a terminal.
    #[serde(default)]
    pub(super) from: Option<String>,
    /// The Rex block the viewer runs in, with its server: its label then follows the worker
    /// (specs/rex.md R-002).
    #[serde(default)]
    rex_block: Option<String>,
    #[serde(default)]
    rex_server: Option<String>,
}

/// What an attached connection is joined to.
pub(super) enum Target {
    Worker(Arc<Terminal>),
    Held(super::held::Joined),
}

/// A label for a Rex pane of a worker: the worker, the pane, the label.
pub(super) type RexLabel = (String, rex_api::Here, String);

/// A Rex pane attached to a worker, and the label it was last given.
pub(super) struct RexPane {
    here: rex_api::Here,
    last: String,
}

impl Daemon {
    /// Give each Rex pane of `worker` the label of its state, where it changed. A pane whose
    /// label cannot be set is let go: Rex is never needed (specs/rex.md R-004).
    pub(super) fn sync_rex_labels(self: &Arc<Self>, worker: &str) {
        let Some(state) = self.worker_state(worker) else {
            return;
        };
        let label = rex_api::label(worker, &state);
        let changed: Vec<rex_api::Here> = {
            let mut panes = self.rex_panes.lock().unwrap_or_else(|p| p.into_inner());
            let Some(list) = panes.get_mut(worker) else {
                return;
            };
            list.iter_mut()
                .filter(|p| p.last != label)
                .map(|p| {
                    p.last = label.clone();
                    p.here.clone()
                })
                .collect()
        };
        if changed.is_empty() {
            return;
        }
        let send = self.rex_labels.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<RexLabel>();
            let d = Arc::downgrade(self);
            std::thread::spawn(move || {
                for (worker, here, label) in rx {
                    if let Err(why) = here.rex.set_label(&here.block, &label) {
                        eprintln!("fleetosd: Rex pane {} of {worker} let go: {why}", here.block);
                        match d.upgrade() {
                            Some(d) => d.forget_rex_pane(&worker, &here.block),
                            None => return,
                        }
                    }
                }
            });
            tx
        });
        for here in changed {
            let _ = send.send((worker.to_owned(), here, label.clone()));
        }
    }

    fn forget_rex_pane(&self, worker: &str, block: &str) {
        let mut panes = self.rex_panes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(list) = panes.get_mut(worker) {
            list.retain(|p| p.here.block != block);
            if list.is_empty() {
                panes.remove(worker);
            }
        }
    }

    pub(super) fn terminal_of(&self, worker: &str) -> Result<Arc<Terminal>, RpcError> {
        let workers = self.workers();
        let w = workers
            .get(worker)
            .ok_or_else(|| RpcError::app("unknown_worker", format!("no worker {worker}")))?;
        w.terminal.clone().ok_or_else(|| {
            RpcError::app(
                "not_a_terminal",
                format!(
                    "{worker} runs headless; spawn with interactive: true, or `[workers] terminal`, \
                     starts one in a terminal you can attach to (kinds: {})",
                    fleetos_proto::AgentKind::with_terminal()
                ),
            )
        })
    }

    /// A hook of a terminal worker: its input to the driver, and what the hook is to print.
    pub(super) async fn terminal_hook(&self, p: Value) -> RpcResult {
        let p: HookParams = params(p)?;
        let term = self.terminal_of(&p.worker)?;
        let output = term.hook(&p.event, p.input).await;
        Ok(json!({ "output": output }))
    }

    /// A terminal worker's screen as text.
    pub(super) fn screen(&self, p: Value) -> RpcResult {
        let p: WorkerParams = params(p)?;
        let term = self.terminal_of(&p.worker)?;
        Ok(json!({ "worker": p.worker, "text": term.screen(), "viewers": term.viewers() }))
    }

    /// Check an attach request: the terminal to join.
    pub(super) async fn attach_target(&self, p: Value) -> Result<(Target, AttachParams), RpcError> {
        let p: AttachParams = params(p)?;
        if let Some(name) = self.held_named(&p.worker) {
            return Ok((Target::Held(self.join_held(name, &p).await?), p));
        }
        Ok((Target::Worker(self.terminal_of(&p.worker)?), p))
    }

    /// Carry an attached connection until either side ends it.
    pub(super) async fn attached(
        self: &Arc<Self>,
        target: Target,
        p: AttachParams,
        person: bool,
        mut read: impl AsyncRead + Unpin,
        mut write: impl AsyncWrite + Unpin + Send + 'static,
    ) -> std::io::Result<()> {
        let term = match target {
            Target::Worker(term) => term,
            Target::Held(joined) => return self.carry_held(joined, read, write).await,
        };
        let (id, mut screen) = term.attach(p.rows, p.cols, person);
        // A viewer in a Rex pane: its label follows the worker while it is attached.
        let rex_block = p.rex_block.clone();
        if let Some(block) = &rex_block {
            let here = rex_api::Here {
                block: block.clone(),
                rex: rex_api::Rex {
                    server: p.rex_server.clone(),
                },
            };
            self.rex_panes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(p.worker.clone())
                .or_default()
                .push(RexPane {
                    here,
                    last: String::new(),
                });
            self.sync_rex_labels(&p.worker);
        }
        eprintln!(
            "fleetosd: attached to {} ({} attached)",
            p.worker,
            term.viewers()
        );
        let mut out = tokio::spawn(async move {
            while let Some(out) = screen.recv().await {
                let (kind, data) = match out {
                    Out::Bytes(b) => (0u8, b),
                    Out::Size(rows, cols) => {
                        let mut d = rows.to_be_bytes().to_vec();
                        d.extend(cols.to_be_bytes());
                        (1u8, d)
                    }
                };
                let mut frame = vec![kind];
                frame.extend((data.len() as u32).to_be_bytes());
                frame.extend(data);
                if write.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });
        let mut head = [0u8; 3];
        loop {
            tokio::select! {
                got = read.read_exact(&mut head) => {
                    if got.is_err() {
                        break;
                    }
                    let len = u16::from_be_bytes([head[1], head[2]]) as usize;
                    let mut data = vec![0u8; len];
                    if read.read_exact(&mut data).await.is_err() {
                        break;
                    }
                    match head[0] {
                        KEYS => term.typed(id, &data),
                        SIZE if len == 4 => term.resize(
                            id,
                            u16::from_be_bytes([data[0], data[1]]),
                            u16::from_be_bytes([data[2], data[3]]),
                        ),
                        _ => {}
                    }
                }
                // The worker ended, which closes its screen, or the viewer went away.
                _ = &mut out => break,
            }
        }
        term.detach(id);
        out.abort();
        // An idle worker kept up for this viewer may be closed now.
        self.notify.notify_waiters();
        if let Some(block) = &rex_block {
            self.forget_rex_pane(&p.worker, block);
        }
        eprintln!(
            "fleetosd: detached from {} ({} attached)",
            p.worker,
            term.viewers()
        );
        Ok(())
    }
}
