//! `fleetos attach <worker>`: join a terminal worker's real TUI from this terminal, whatever it
//! is (Rex, Warp, iTerm, an ssh session). Ctrl-] detaches; the worker keeps running.
//!
//! The wire is fleetosd's (crates/daemon/src/server/terminal.rs): one `attach` request, then the
//! agent's bytes one way and `[kind][len u16][data]` frames the other.

use std::io::{Read, Write};
use std::os::fd::AsFd;

use fleetos_daemon::Paths;
use ratatui::crossterm::terminal;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

/// Ctrl-]: the key that detaches, as in telnet.
const DETACH: u8 = 0x1d;

fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut f = vec![kind];
    f.extend((data.len() as u16).to_be_bytes());
    f.extend(data);
    f
}

fn size_frame() -> Option<Vec<u8>> {
    let (cols, rows) = terminal::size().ok()?;
    let mut data = rows.to_be_bytes().to_vec();
    data.extend(cols.to_be_bytes());
    Some(frame(1, &data))
}

/// How an attach ended.
pub enum Ended {
    /// Ctrl-]: the worker goes on.
    Detached,
    /// The worker's process ended.
    WorkerGone,
}

/// Attach this terminal to `worker` until Ctrl-] or the worker ends. The terminal is put back
/// as it was either way.
pub async fn attach(paths: &Paths, worker: &str) -> Result<Ended, String> {
    let (cols, rows) = terminal::size().map_err(|e| format!("not a terminal: {e}"))?;
    let stream = UnixStream::connect(paths.socket())
        .await
        .map_err(|e| format!("cannot reach fleetosd: {e}"))?;
    let (read, mut write) = stream.into_split();
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "attach",
        "params": { "worker": worker, "rows": rows, "cols": cols } });
    let mut line = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
    line.push(b'\n');
    write.write_all(&line).await.map_err(|e| e.to_string())?;
    let mut read = BufReader::new(read);
    let mut answer = String::new();
    read.read_line(&mut answer)
        .await
        .map_err(|e| e.to_string())?;
    let answer: Value = serde_json::from_str(&answer).map_err(|_| "fleetosd closed the connection".to_string())?;
    if let Some(msg) = answer.pointer("/error/message").and_then(Value::as_str) {
        return Err(msg.to_owned());
    }

    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    // The alternate screen keeps this terminal's own scrollback as it was.
    print!("\x1b[?1049h");
    let _ = std::io::stdout().flush();
    let keys = Keys::start();
    let ended = carry(read, write, &keys).await;
    keys.stop();
    print!("\x1b[0m\x1b[?1049l");
    let _ = std::io::stdout().flush();
    let _ = terminal::disable_raw_mode();
    Ok(ended)
}

async fn carry(
    mut read: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut write: tokio::net::unix::OwnedWriteHalf,
    keys: &Keys,
) -> Ended {
    let mut resized = signal(SignalKind::window_change()).ok();
    let mut out = std::io::stdout();
    let mut buf = vec![0u8; 16 * 1024];
    let mut keys_rx = keys.rx.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        tokio::select! {
            got = read.read(&mut buf) => match got {
                Ok(0) | Err(_) => return Ended::WorkerGone,
                Ok(n) => {
                    let _ = out.write_all(&buf[..n]);
                    let _ = out.flush();
                }
            },
            Some(bytes) = keys_rx.recv() => {
                if let Some(at) = bytes.iter().position(|b| *b == DETACH) {
                    if at > 0 {
                        let _ = write.write_all(&frame(0, &bytes[..at])).await;
                    }
                    return Ended::Detached;
                }
                if write.write_all(&frame(0, &bytes)).await.is_err() {
                    return Ended::WorkerGone;
                }
            }
            Some(()) = async { match resized.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => {
                if let Some(f) = size_frame() {
                    let _ = write.write_all(&f).await;
                }
            }
        }
    }
}

/// Keys read from stdin on a thread of their own, which stops when told: it waits on stdin and
/// a pipe together, so it never takes a key meant for whatever runs after the attach.
struct Keys {
    rx: std::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    stop: std::os::fd::OwnedFd,
    thread: std::thread::JoinHandle<()>,
}

impl Keys {
    fn start() -> Keys {
        let (tx, rx) = mpsc::unbounded_channel();
        let (stop_rx, stop) = rustix::pipe::pipe().expect("pipe");
        let thread = std::thread::spawn(move || {
            let stdin = std::io::stdin();
            let stdin_fd = stdin.as_fd();
            let mut buf = [0u8; 4096];
            loop {
                let mut fds = [
                    rustix::event::PollFd::new(&stdin_fd, rustix::event::PollFlags::IN),
                    rustix::event::PollFd::new(&stop_rx, rustix::event::PollFlags::IN),
                ];
                if rustix::event::poll(&mut fds, None).is_err() {
                    break;
                }
                if !fds[1].revents().is_empty() {
                    break;
                }
                if fds[0].revents().is_empty() {
                    continue;
                }
                match stdin.lock().read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Keys {
            rx: std::sync::Mutex::new(rx),
            stop,
            thread,
        }
    }

    fn stop(self) {
        let _ = rustix::io::write(&self.stop, b"x");
        let _ = self.thread.join();
    }
}

/// `fleetos terminal-hook <event>`, run by a terminal worker's Claude Code hooks: hand the
/// hook's input to fleetosd and print what the hook is to answer. Prints nothing when fleetosd
/// cannot be reached, so the agent goes on as if no hook were set.
pub async fn hook(paths: Paths, event: &str) -> std::process::ExitCode {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let Ok(worker) = std::env::var("FLEETOS_WORKER") else {
        return std::process::ExitCode::SUCCESS;
    };
    let input: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let answer = fleetos_daemon::Client::new(paths)
        .call(
            "terminal_hook",
            json!({ "worker": worker, "event": event, "input": input }),
        )
        .await;
    if let Some(out) = answer.ok().as_ref().and_then(|v| v["output"].as_str()) {
        print!("{out}");
    }
    std::process::ExitCode::SUCCESS
}
