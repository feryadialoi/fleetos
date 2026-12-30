//! The person's own window: this terminal and a held program, byte for byte.

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};

use rustix::process::{Signal, getpid, kill_process};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};
use signal_hook::consts::{SIGINT, SIGTERM, SIGWINCH};

use crate::client::{self, Client, PATIENCE, Place};
use crate::proto::{self, Start, frame};

/// Why a program is not held.
pub enum Not {
    /// The caller is an agent's process: it gets the program itself, and nothing is said.
    ForAgents,
    /// There is no holder to be had.
    Holder(String),
}

/// Run `argv` in a holder with this terminal as its window. Returns its exit code once it ended.
pub fn run(place: Place, mut start: Command, argv: Vec<Vec<u8>>) -> Result<u8, Not> {
    use std::os::unix::ffi::OsStringExt;
    let not = |e: std::io::Error| Not::Holder(e.to_string());
    let (rows, cols) = size();
    let mut first = Start {
        argv,
        env: std::env::vars_os().flat_map(|(k, v)| [k.into_vec(), v.into_vec()]).collect(),
        cwd: here().map_err(not)?,
        umask: umask(),
        rows,
        cols,
        taken: Vec::new(),
    };
    // On a thread of its own, so that no stuck holder or lock keeps the person waiting.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(client::ensure(&place, &mut start)));
    let (mut c, taken) = match rx.recv_timeout(PATIENCE) {
        Ok(Ok(got)) => got,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::Other => return Err(Not::ForAgents),
        Ok(Err(e)) => return Err(not(e)),
        Err(_) => return Err(Not::Holder("it does not answer".into())),
    };
    first.taken = taken;
    // It answers, so it is not stuck: a program that takes long to start is waited for.
    c.stream.set_read_timeout(None).map_err(not)?;
    c.stream.set_write_timeout(None).map_err(not)?;
    match c.ask(proto::START, &first.encode()).map_err(not)? {
        (proto::STARTED, _) => Ok(carry(c)),
        (_, why) => Err(Not::Holder(String::from_utf8_lossy(&why).into_owned())),
    }
}

/// The folder as the shell calls it, links and all.
fn here() -> std::io::Result<PathBuf> {
    let real = std::env::current_dir()?;
    let said = std::env::var_os("PWD").map(PathBuf::from);
    Ok(said.filter(|p| p.is_absolute() && p.canonicalize().is_ok_and(|c| c == real)).unwrap_or(real))
}

fn umask() -> u32 {
    let mask = rustix::process::umask(rustix::fs::Mode::empty());
    rustix::process::umask(mask);
    u32::from(mask.as_raw_mode())
}

fn size() -> (u16, u16) {
    match tcgetwinsize(std::io::stdout()) {
        Ok(w) if w.ws_row > 0 && w.ws_col > 0 => (w.ws_row, w.ws_col),
        _ => (24, 80),
    }
}

/// This terminal's settings as the shell left them.
struct Tty(Option<Termios>);

impl Tty {
    fn raw() -> Tty {
        let before = tcgetattr(std::io::stdin()).ok();
        if let Some(mut t) = before.clone() {
            t.make_raw();
            let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &t);
        }
        Tty(before)
    }

    fn back(&self) {
        if let Some(t) = &self.0 {
            let _ = tcsetattr(std::io::stdin(), OptionalActions::Drain, t);
        }
    }
}

/// Undoes what a program may have turned on in a terminal, for one that could not do it itself.
const RESET: &[u8] = b"\x1b[=0u\x1b[<99u\x1b[>4m\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?1l\x1b>\x1b[?1049l\x1b[?25h\x1b[0m\r\n";

fn carry(mut c: Client) -> u8 {
    let tty = Arc::new(Mutex::new(Tty::raw()));
    let Ok(up) = c.stream.try_clone() else {
        tty.lock().unwrap_or_else(|p| p.into_inner()).back();
        return 1;
    };
    // Keys and sizes come from two threads, each frame whole.
    let up = Arc::new(Mutex::new(up));
    let send = |up: &Mutex<UnixStream>, kind: u8, data: &[u8]| {
        up.lock().unwrap_or_else(|p| p.into_inner()).write_all(&frame(kind, data))
    };
    let send_size = move |up: &Mutex<UnixStream>| {
        let (rows, cols) = size();
        let _ = send(up, proto::SIZE, &proto::size(rows, cols));
    };

    let keys = up.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut buf = [0u8; 16 * 1024];
        loop {
            match rustix::io::read(stdin.as_fd(), &mut buf) {
                Err(rustix::io::Errno::INTR) => {}
                Err(rustix::io::Errno::AGAIN) => wait(stdin.as_fd(), rustix::event::PollFlags::IN),
                // The terminal is gone: so is this window, and the program goes on.
                Ok(0) | Err(_) => std::process::exit(129),
                Ok(n) => {
                    if send(&keys, proto::INPUT, &buf[..n]).is_err() {
                        return;
                    }
                }
            }
        }
    });

    if let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGWINCH, SIGTERM, SIGINT]) {
        let (up, tty) = (Arc::clone(&up), Arc::clone(&tty));
        std::thread::spawn(move || {
            for signal in signals.forever() {
                if signal == SIGWINCH {
                    send_size(&up);
                } else {
                    tty.lock().unwrap_or_else(|p| p.into_inner()).back();
                    std::process::exit(128 + signal);
                }
            }
        });
    }
    // It may have changed before anyone listened.
    send_size(&up);

    let mut buf = vec![0u8; 128 * 1024];
    let mut dims = size();
    let mut paused = false;
    loop {
        loop {
            let (kind, data) = match c.frames.take() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(_) => return lost(&tty),
            };
            match kind {
                proto::OUTPUT if !paused => show(data),
                proto::SIZED => dims = proto::size_of(data).unwrap_or(dims),
                proto::REPLAY => show(&drawn(dims, data)),
                proto::HERE => paused = false,
                proto::ELSEWHERE => {
                    paused = true;
                    let place = String::from_utf8_lossy(data);
                    show(b"\x1b[0m\x1b[H\x1b[2J");
                    show(format!("In use in {place}. Press any key to go on here.\r\n").as_bytes());
                }
                proto::STOPPED => {
                    let mut t = tty.lock().unwrap_or_else(|p| p.into_inner());
                    t.back();
                    // The shell takes over here, until `fg`.
                    let _ = kill_process(getpid(), Signal::STOP);
                    *t = Tty::raw();
                    drop(t);
                    send_size(&up);
                    let _ = send(&up, proto::CONTINUE, b"");
                }
                proto::ENDED => {
                    tty.lock().unwrap_or_else(|p| p.into_inner()).back();
                    return match data {
                        [0, code] => *code,
                        [1, signal] => {
                            show(RESET);
                            128u8.saturating_add(*signal)
                        }
                        _ => 1,
                    };
                }
                _ => {}
            }
        }
        match c.stream.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Ok(0) | Err(_) => return lost(&tty),
            Ok(n) => c.frames.push(&buf[..n]),
        }
    }
}

/// The holder went away without a word.
fn lost(tty: &Mutex<Tty>) -> u8 {
    tty.lock().unwrap_or_else(|p| p.into_inner()).back();
    show(RESET);
    eprintln!("fleetos: this window lost its session. `fleetos held` shows whether it still runs.");
    1
}

/// All of `bytes` to the terminal. When that is gone, so is this window.
fn show(mut bytes: &[u8]) {
    let out = std::io::stdout();
    while !bytes.is_empty() {
        match rustix::io::write(out.as_fd(), bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(rustix::io::Errno::INTR) => {}
            // Another program can leave a shared terminal in this mode.
            Err(rustix::io::Errno::AGAIN) => wait(out.as_fd(), rustix::event::PollFlags::OUT),
            Err(_) => std::process::exit(129),
        }
    }
}

fn wait(fd: std::os::fd::BorrowedFd<'_>, flags: rustix::event::PollFlags) {
    let _ = rustix::event::poll(&mut [rustix::event::PollFd::new(&fd, flags)], None);
}

/// What brings this terminal to the program's screen as it is, given what it wrote.
fn drawn((rows, cols): (u16, u16), written: &[u8]) -> Vec<u8> {
    let mut p = vt100::Parser::new(rows, cols, 0);
    p.process(&crate::repeat::Repeats::default().expand(written));
    let screen = p.screen();
    let mut out = b"\x1b[0m\x1b[H\x1b[2J".to_vec();
    out.extend(screen.contents_formatted());
    out.extend(screen.input_mode_formatted());
    out.extend(screen.cursor_state_formatted());
    out
}
