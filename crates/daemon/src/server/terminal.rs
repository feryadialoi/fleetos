//! Terminal workers (fleetos_workers::terminal): attaching to one, reading its screen, and the
//! route its hooks take back to its driver.
//!
//! Attach starts as one JSON-RPC request on a connection, `attach {worker, rows, cols}`, and
//! its one response. After a successful response the connection carries the terminal as frames
//! both ways. From fleetosd, `[kind u8][len u32 big-endian][data]`: kind 0 bytes the agent
//! wrote, kind 1 the size of its screen (`rows u16`, `cols u16`), sent first and whenever it
//! changes, each followed by a redraw. To fleetosd, `[kind u8][len u16 big-endian][data]`:
//! kind 0 keys, kind 1 this viewer's new size. Closing it detaches; the agent keeps running.

use std::sync::Arc;

use fleetos_workers::terminal::{Out, Terminal};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::{Daemon, RpcResult, params};
use crate::rpc::RpcError;

/// Frame kinds from an attached client.
const KEYS: u8 = 0;
const SIZE: u8 = 1;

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
    worker: String,
    rows: u16,
    cols: u16,
}

impl Daemon {
    fn terminal_of(&self, worker: &str) -> Result<Arc<Terminal>, RpcError> {
        let workers = self.workers();
        let w = workers
            .get(worker)
            .ok_or_else(|| RpcError::app("unknown_worker", format!("no worker {worker}")))?;
        w.terminal.clone().ok_or_else(|| {
            RpcError::app(
                "not_a_terminal",
                format!(
                    "{worker} runs headless; `[workers] terminal = [\"claude\", \"agy\"]` starts \
                     those kinds in a terminal you can attach to"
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
    pub(super) fn attach_target(
        &self,
        p: Value,
    ) -> Result<(Arc<Terminal>, AttachParams), RpcError> {
        let p: AttachParams = params(p)?;
        Ok((self.terminal_of(&p.worker)?, p))
    }

    /// Carry an attached connection until either side ends it.
    pub(super) async fn attached(
        &self,
        term: Arc<Terminal>,
        p: AttachParams,
        mut read: BufReader<OwnedReadHalf>,
        mut write: OwnedWriteHalf,
    ) -> std::io::Result<()> {
        let (id, mut screen) = term.attach(p.rows, p.cols);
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
        eprintln!(
            "fleetosd: detached from {} ({} attached)",
            p.worker,
            term.viewers()
        );
        Ok(())
    }
}
