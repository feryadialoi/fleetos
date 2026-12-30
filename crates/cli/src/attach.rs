//! `fleetos attach <worker>`: join a terminal worker's real TUI from this terminal, whatever it
//! is (Rex, Warp, iTerm, an ssh session). Ctrl-] detaches; the worker keeps running.
//!
//! The wire is fleetosd's (crates/daemon/src/server/terminal.rs): one `attach` request, then
//! frames both ways. What the agent writes is played into a screen of its own here, and this
//! terminal is sent only the changes, below them a status line on the last row. So the agent
//! never writes over that line, and a screen bigger than this terminal (another viewer is the
//! active one) is shown cut to fit instead of garbled.

use std::io::{Read, Write};
use std::os::fd::AsFd;

use fleetos_daemon::Paths;
use ratatui::crossterm::terminal;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

/// Ctrl-], the key that detaches (as in telnet), as a terminal may send it: the plain byte,
/// and once the agent has turned on the kitty keyboard protocol or xterm's modifyOtherKeys, as
/// those encode it (a press, or a press with its event type).
const DETACH: [&[u8]; 4] = [b"\x1d", b"\x1b[93;5u", b"\x1b[93;5:1u", b"\x1b[27;5;93~"];

/// Where in `bytes` a Ctrl-] starts, if it is there.
fn detach_at(bytes: &[u8]) -> Option<usize> {
    (0..bytes.len()).find(|&i| DETACH.iter().any(|k| bytes[i..].starts_with(k)))
}

/// Undoes what the agent may have turned on in this terminal: the kitty keyboard protocol,
/// modifyOtherKeys, bracketed paste, mouse and focus reports, application cursor keys and
/// keypad, a hidden cursor and colors.
const RESET: &str = "\x1b[=0u\x1b[<99u\x1b[>4m\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?1l\x1b>\x1b[?25h\x1b[0m";

/// One frame to fleetosd: kind, a 2-byte length, the data. `data` must be under 64 KiB.
pub(crate) fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut f = vec![kind];
    f.extend((data.len() as u16).to_be_bytes());
    f.extend(data);
    f
}

/// The size this terminal asks for: all of it but the status line.
fn size_data(rows: u16, cols: u16) -> Vec<u8> {
    let mut data = rows.saturating_sub(1).max(1).to_be_bytes().to_vec();
    data.extend(cols.to_be_bytes());
    data
}

/// The agent's screen as this terminal shows it.
struct View {
    worker: String,
    screen: vt100::Parser,
    /// The screen as last sent to this terminal.
    prev: vt100::Screen,
    /// This terminal's size.
    rows: u16,
    cols: u16,
    repeats: fleetos_holder::repeat::Repeats,
    /// Send it all at the next draw: the screen or this terminal changed size.
    fresh: bool,
}

impl View {
    fn new(worker: &str, rows: u16, cols: u16) -> View {
        let screen = vt100::Parser::new(rows.saturating_sub(1).max(1), cols.max(1), 0);
        View {
            worker: worker.to_owned(),
            prev: screen.screen().clone(),
            screen,
            repeats: Default::default(),
            rows,
            cols,
            fresh: true,
        }
    }

    /// The agent's screen is now `rows` x `cols`; a redraw follows.
    fn sized(&mut self, rows: u16, cols: u16) {
        self.screen = vt100::Parser::new(rows.max(1), cols.max(1), 0);
        self.fresh = true;
    }

    /// The same for a held session: what it writes next builds on the screen it has.
    fn reshaped(&mut self, rows: u16, cols: u16) {
        self.screen.screen_mut().set_size(rows.max(1), cols.max(1));
        self.fresh = true;
    }

    fn resized(&mut self, rows: u16, cols: u16) {
        (self.rows, self.cols) = (rows, cols);
        self.fresh = true;
    }

    fn play(&mut self, bytes: &[u8]) {
        self.screen.process(&self.repeats.expand(bytes));
    }

    /// What turns this terminal into the agent's screen and the status line.
    fn draw(&mut self) -> Vec<u8> {
        let screen = self.screen.screen();
        let (rows, cols) = screen.size();
        let room = self.rows.saturating_sub(1).max(1);
        let cut = rows > room || cols > self.cols;
        // One synchronized update, so the terminal never shows half of it.
        let mut out = b"\x1b[?2026h".to_vec();
        if self.fresh {
            out.extend(b"\x1b[0m\x1b[H\x1b[2J");
            out.extend(screen.input_mode_formatted());
        } else {
            out.extend(screen.input_mode_diff(&self.prev));
        }
        // With a screen taller than this terminal, the rows around its cursor.
        let top = if cut {
            let (row, _) = screen.cursor_position();
            (row + 1).saturating_sub(room).min(rows.saturating_sub(room))
        } else {
            0
        };
        if !cut && self.fresh {
            out.extend(screen.contents_formatted());
        } else if !cut {
            out.extend(screen.contents_diff(&self.prev));
        } else {
            let lines: Vec<Vec<u8>> = screen.rows_formatted(0, cols.min(self.cols)).collect();
            for (i, line) in lines.iter().skip(usize::from(top)).take(usize::from(room)).enumerate() {
                out.extend(format!("\x1b[{};1H\x1b[0m\x1b[2K", i + 1).as_bytes());
                out.extend(line);
            }
        }
        // A thin rule with the name set into it, so it reads as the edge of the agent's screen.
        let mut status = format!("\u{2500}\u{2500} \u{25a3} {} \u{b7} Ctrl-] detach", self.worker);
        if cut {
            status.push_str(" \u{b7} sized for another screen: type to fit it here");
        }
        status.push(' ');
        let status: String = status.chars().take(usize::from(self.cols)).collect();
        let pad = usize::from(self.cols).saturating_sub(status.chars().count());
        out.extend(
            format!(
                "\x1b[{};1H\x1b[0m\x1b[2m{status}{}\x1b[0m",
                self.rows,
                "\u{2500}".repeat(pad)
            )
            .as_bytes(),
        );
        // Back to the agent's colors and cursor, which the next changes build on.
        out.extend(screen.attributes_formatted());
        if cut {
            let (row, col) = screen.cursor_position();
            if row >= top && row - top < room && col < self.cols {
                out.extend(format!("\x1b[{};{}H", row - top + 1, col + 1).as_bytes());
            }
            out.extend(if screen.hide_cursor() { &b"\x1b[?25l"[..] } else { &b"\x1b[?25h"[..] });
        } else {
            out.extend(screen.cursor_state_formatted());
        }
        out.extend(b"\x1b[?2026l");
        self.prev = screen.clone();
        self.fresh = false;
        out
    }
}

/// How an attach ended.
pub enum Ended {
    /// Ctrl-]: the worker goes on.
    Detached,
    /// The worker's process ended.
    WorkerGone,
}

/// Attach this terminal to `worker` until Ctrl-] or the worker ends. The terminal is put back
/// as it was either way. `name@computer` is one on a computer that joined this one.
///
/// A connection that closes is not taken as the worker's end until fleetosd says so: when
/// fleetosd itself went away (a restart, a crash), it is started again, which brings its
/// workers back, and this terminal joins the worker anew.
pub async fn attach(paths: &Paths, worker: &str) -> Result<Ended, String> {
    if let Some(held) = crate::hold::find(paths, worker) {
        return attach_held(held, worker).await;
    }
    // Rejoins in a row that ended within a few seconds: past a few, something is wrong.
    let mut quick = 0;
    loop {
        let began = std::time::Instant::now();
        match attach_once(paths, worker).await? {
            Once::Ended(ended) => return Ok(ended),
            Once::Lost(why) => return Err(why),
            Once::Closed => {}
        }
        quick = if began.elapsed() < std::time::Duration::from_secs(5) { quick + 1 } else { 0 };
        if quick > 3 {
            return Err(format!("the connection to {worker} keeps closing; see fleetos status"));
        }
        let client = fleetos_daemon::Client::new(paths.clone());
        if worker.contains('@') && client.call("ping", Value::Null).await.is_ok() {
            // fleetosd is there and gave no reason, so it ended on its computer.
            return Ok(Ended::WorkerGone);
        }
        if let Ok(v) = client.call("status", json!({ "worker": worker })).await {
            let live = v
                .as_array()
                .into_iter()
                .flatten()
                .any(|w| w["name"] == worker && w["state"] != "exited");
            if !live {
                return Ok(Ended::WorkerGone);
            }
            continue;
        }
        eprintln!("\r\nfleetosd stopped; starting it again to rejoin {worker} (Ctrl-C to stop)");
        crate::start_daemon(paths).await?;
    }
}

/// How one attach ended: as the worker or the person said, for a reason fleetosd gave, or with
/// the connection closed.
enum Once {
    Ended(Ended),
    Lost(String),
    Closed,
}

/// Join a session of the person's own, which the holder keeps (specs/held-sessions.md R-008).
async fn attach_held(mut held: fleetos_holder::client::Client, name: &str) -> Result<Ended, String> {
    use fleetos_holder::proto;
    let (cols, rows) = terminal::size().map_err(|e| format!("not a terminal: {e}"))?;
    let join = proto::Join {
        name: name.to_owned(),
        place: "another terminal".to_owned(),
        rows: rows.saturating_sub(1).max(1),
        cols,
    };
    match held.ask(proto::JOIN, &join.encode()).map_err(|e| e.to_string())? {
        (proto::STARTED, _) => {}
        (_, why) => return Err(String::from_utf8_lossy(&why).into_owned()),
    }
    let mut view = View::new(name, rows, cols);
    let mut out = std::io::stdout();
    // The screen as it is comes right behind the answer.
    let (mut sized, mut drawn) = (false, false);
    while !(sized && drawn) {
        let (kind, data) = held.answer().map_err(|e| e.to_string())?;
        sized |= kind == proto::SIZED;
        drawn |= kind == proto::REPLAY;
        Wire::Held.show(&mut view, kind, &data);
    }
    let rest = held.frames.rest();
    let stream = held.stream;
    stream.set_nonblocking(true).map_err(|e| e.to_string())?;
    let (read, write) = UnixStream::from_std(stream).map_err(|e| e.to_string())?.into_split();
    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    let _ = out.write_all(format!("\x1b[?1049h\x1b]0;{name} \u{b7} Ctrl-] detaches\x07").as_bytes());
    let _ = out.write_all(&view.draw());
    let _ = out.flush();
    let (keys, keys_rx) = Keys::start();
    let ended = carry(BufReader::new(read), write, keys_rx, view, Wire::Held, rest).await;
    keys.stop();
    print!("{RESET}\x1b[?1049l\x1b]0;\x07");
    let _ = out.flush();
    let _ = terminal::disable_raw_mode();
    match ended {
        Once::Ended(e) => Ok(e),
        Once::Lost(why) => Err(why),
        Once::Closed => Err(format!("the connection to {name} closed; see `fleetos held`")),
    }
}

/// Who is on the other end: fleetosd with a worker, or the holder with the person's own session.
#[derive(Clone, Copy)]
enum Wire {
    Worker,
    Held,
}

impl Wire {
    fn frame(self, kind: u8, data: &[u8]) -> Vec<u8> {
        use fleetos_holder::proto;
        match self {
            Wire::Worker => frame(kind, data),
            Wire::Held if kind == 0 => proto::frame(proto::INPUT, data),
            Wire::Held => proto::frame(proto::SIZE, data),
        }
    }

    /// One frame from the other end: whether it says that the program ended.
    fn show(self, view: &mut View, kind: u8, data: &[u8]) -> bool {
        use fleetos_holder::proto;
        let size = || match data {
            [a, b, c, d] => Some((u16::from_be_bytes([*a, *b]), u16::from_be_bytes([*c, *d]))),
            _ => None,
        };
        match (self, kind) {
            (Wire::Worker, 0) | (Wire::Held, proto::OUTPUT | proto::REPLAY) => view.play(data),
            (Wire::Worker, 1) => {
                if let Some((rows, cols)) = size() {
                    view.sized(rows, cols);
                }
            }
            (Wire::Held, proto::SIZED) => {
                if let Some((rows, cols)) = size() {
                    view.reshaped(rows, cols);
                }
            }
            (Wire::Held, proto::ENDED) => return true,
            _ => {}
        }
        false
    }
}

async fn attach_once(paths: &Paths, worker: &str) -> Result<Once, String> {
    let (cols, rows) = terminal::size().map_err(|e| format!("not a terminal: {e}"))?;
    let stream = UnixStream::connect(paths.socket())
        .await
        .map_err(|e| format!("cannot reach fleetosd: {e}"))?;
    let (read, mut write) = stream.into_split();
    let mut params = json!({ "worker": worker, "rows": rows.saturating_sub(1).max(1), "cols": cols });
    if let Some((there, host)) = worker.rsplit_once('@') {
        params["worker"] = json!(there);
        params["host"] = json!(host);
    }
    // In a Rex pane, fleetosd keeps its label in step with the worker (specs/rex.md R-002).
    if let Some(here) = rex_api::Here::from_env() {
        params["rex_block"] = json!(here.block);
        params["rex_server"] = json!(here.rex.server);
    }
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "attach", "params": params });
    let mut line = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
    line.push(b'\n');
    write.write_all(&line).await.map_err(|e| e.to_string())?;
    let mut read = BufReader::new(read);
    let mut answer = String::new();
    read.read_line(&mut answer)
        .await
        .map_err(|e| e.to_string())?;
    let answer: Value =
        serde_json::from_str(&answer).map_err(|_| "fleetosd closed the connection".to_string())?;
    if let Some(msg) = answer.pointer("/error/message").and_then(Value::as_str) {
        return Err(msg.to_owned());
    }

    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    // The alternate screen keeps this terminal's own scrollback as it was; the title says how
    // to leave.
    print!("\x1b[?1049h\x1b]0;{worker} · Ctrl-] detaches\x07");
    let _ = std::io::stdout().flush();
    let (keys, keys_rx) = Keys::start();
    let ended = carry(read, write, keys_rx, View::new(worker, rows, cols), Wire::Worker, Vec::new()).await;
    keys.stop();
    print!("{RESET}\x1b[?1049l\x1b]0;\x07");
    let _ = std::io::stdout().flush();
    let _ = terminal::disable_raw_mode();
    Ok(ended)
}

/// The whole frames fleetosd sent so far (kind, a 4-byte length, the data), taken out of
/// `pending`; a frame not yet whole stays there.
pub(crate) fn take_frames(pending: &mut Vec<u8>) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while pending.len() - at >= 5 {
        let len = u32::from_be_bytes([
            pending[at + 1],
            pending[at + 2],
            pending[at + 3],
            pending[at + 4],
        ]) as usize;
        if pending.len() - at - 5 < len {
            break;
        }
        out.push((pending[at], pending[at + 5..at + 5 + len].to_vec()));
        at += 5 + len;
    }
    pending.drain(..at);
    out
}

async fn carry(
    mut read: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut write: tokio::net::unix::OwnedWriteHalf,
    mut keys_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut view: View,
    wire: Wire,
    // Bytes of a frame not yet whole.
    mut pending: Vec<u8>,
) -> Once {
    let mut resized = signal(SignalKind::window_change()).ok();
    let mut out = std::io::stdout();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            got = read.read(&mut buf) => match got {
                Ok(0) | Err(_) => return Once::Closed,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    let got = take_frames(&mut pending);
                    for (kind, data) in &got {
                        if matches!(wire, Wire::Worker) && *kind == 2 {
                            return Once::Lost(String::from_utf8_lossy(data).into_owned());
                        }
                        if wire.show(&mut view, *kind, data) {
                            return Once::Ended(Ended::WorkerGone);
                        }
                    }
                    if !got.is_empty() {
                        let _ = out.write_all(&view.draw());
                        let _ = out.flush();
                    }
                }
            },
            Some(bytes) = keys_rx.recv() => {
                if let Some(at) = detach_at(&bytes) {
                    if at > 0 {
                        let _ = write.write_all(&wire.frame(0, &bytes[..at])).await;
                    }
                    return Once::Ended(Ended::Detached);
                }
                if write.write_all(&wire.frame(0, &bytes)).await.is_err() {
                    return Once::Closed;
                }
            }
            Some(()) = async { match resized.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => {
                if let Ok((cols, rows)) = terminal::size() {
                    view.resized(rows, cols);
                    let _ = write.write_all(&wire.frame(1, &size_data(rows, cols))).await;
                    let _ = out.write_all(&view.draw());
                    let _ = out.flush();
                }
            }
        }
    }
}

/// Keys read from stdin on a thread of their own, which stops when told: it waits on stdin and
/// a pipe together, so it never takes a key meant for whatever runs after the attach.
pub(crate) struct Keys {
    stop: std::os::fd::OwnedFd,
    thread: std::thread::JoinHandle<()>,
}

impl Keys {
    pub(crate) fn start() -> (Keys, mpsc::UnboundedReceiver<Vec<u8>>) {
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
        (Keys { stop, thread }, rx)
    }

    pub(crate) fn stop(self) {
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
    // Only a terminal worker's hooks have anything to say; agy's run for every session.
    let Ok(worker) = std::env::var("FLEETOS_WORKER") else {
        return std::process::ExitCode::SUCCESS;
    };
    if std::env::var_os("FLEETOS_TERMINAL").is_none() {
        return std::process::ExitCode::SUCCESS;
    }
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

#[cfg(test)]
mod tests {
    use super::detach_at;

    #[test]
    fn ctrl_bracket_detaches_in_every_keyboard_mode() {
        assert_eq!(detach_at(b"\x1d"), Some(0));
        assert_eq!(detach_at(b"ab\x1d"), Some(2));
        assert_eq!(detach_at(b"\x1b[93;5u"), Some(0));
        assert_eq!(detach_at(b"x\x1b[93;5:1u"), Some(1));
        assert_eq!(detach_at(b"\x1b[27;5;93~"), Some(0));
        // A release, another key, and Esc alone go to the agent.
        assert_eq!(detach_at(b"\x1b[93;5:3u"), None);
        assert_eq!(detach_at(b"\x1b[97;5u"), None);
        assert_eq!(detach_at(b"\x1b"), None);
    }
}
