//! The holder: one thread that waits on every PTY and viewer at once and copies bytes. It wakes
//! only when there is something to copy, a program changed state, or a viewer that is behind has
//! run out of time.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, WaitOptions, kill_process_group, waitpid};

use crate::proto::{self, Frames, Join, Report, Seen, Session as Listed, Start};
use crate::sys;

/// What is kept of each program's output, to draw its screen for a viewer that joins.
const KEPT: usize = 1024 * 1024;
/// Its first bytes are kept as well: there it sets its terminal up.
const FIRST: usize = 16 * 1024;
/// A viewer this far behind holds the program back.
const BEHIND: usize = 1024 * 1024;
/// For how long, when there are others.
const PATIENCE: Duration = Duration::from_secs(5);
/// Read at most this much of one program before the others get their turn.
const TURN: usize = 64 * 1024;
/// How often a program that writes much is looked at again before what it wrote goes on.
const WAITS: u32 = 200;
/// How long the output of an ended program is waited for when something it started still has its
/// terminal open.
const LAST_WORDS: Duration = Duration::from_millis(100);
/// A program that wrote nothing for this long is quiet.
const QUIET: Duration = Duration::from_millis(700);
/// One that goes on for this long is writing: a clock that ticks, or one redraw, is not.
const STEADY: Duration = Duration::from_millis(300);
/// What comes this soon after a key is its echo.
const ECHO: Duration = Duration::from_millis(150);
/// A program told to end that is still there after this is killed.
const END_WAIT: Duration = Duration::from_secs(5);
/// A holder nobody gave a session goes away.
const UNUSED: Duration = Duration::from_secs(10);

pub struct Options {
    pub socket: PathBuf,
    /// What runs a program given as its last arguments with `crate::run`.
    pub runner: Vec<OsString>,
    /// Whether this process is fleetosd: it may use the holder itself, whatever started it, and
    /// what it starts may not.
    pub is_daemon: Box<dyn Fn(u32) -> bool>,
}

/// Bytes on their way to a descriptor that may not take them all at once.
#[derive(Default)]
struct Queue(VecDeque<u8>);

impl Queue {
    /// Write what is waiting: whether the other end is still there.
    fn flush(&mut self, mut to: impl FnMut(&[u8]) -> std::io::Result<usize>) -> bool {
        while !self.0.is_empty() {
            match to(self.0.as_slices().0) {
                Ok(0) => return false,
                Ok(n) => drop(self.0.drain(..n)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
        if self.0.capacity() > TURN {
            self.0 = VecDeque::new();
        }
        true
    }
}

struct Conn {
    id: u64,
    stream: UnixStream,
    frames: Frames,
    out: Queue,
    /// Since when it has been too far behind.
    behind: Option<Instant>,
    /// Gone, or to be let go once `out` is empty.
    gone: bool,
    closing: bool,
    /// It was answered with `READY`.
    allowed: bool,
    /// It is told of every change.
    watches: bool,
    view: Option<View>,
}

struct View {
    session: u64,
    /// The person's own window: it is sent raw bytes, so it is told to stop when it is not here.
    window: bool,
    place: String,
    size: (u16, u16),
}

impl Conn {
    fn send(&mut self, kind: u8, data: &[u8]) {
        if self.gone {
            return;
        }
        let mut head = [kind, 0, 0, 0, 0];
        head[1..].copy_from_slice(&(data.len() as u32).to_be_bytes());
        self.out.0.extend(head);
        self.out.0.extend(data);
        self.flush();
    }

    fn flush(&mut self) {
        let stream = &self.stream;
        if !self.out.flush(|b| (&mut &*stream).write(b)) {
            self.gone = true;
        }
        if self.out.0.len() < BEHIND {
            self.behind = None;
        } else if self.behind.is_none() {
            self.behind = Some(Instant::now());
        }
    }

    fn refuse(&mut self, why: &str) {
        self.send(proto::REFUSED, why.as_bytes());
        self.closing = true;
    }
}

struct Held {
    id: u64,
    name: String,
    program: String,
    cwd: String,
    /// Its runner's.
    runner: Pid,
    since: u64,
    /// Kept open for resizing; `fd` is a copy of it to read and write.
    master: Box<dyn MasterPty + Send>,
    fd: OwnedFd,
    keys: Queue,
    size: (u16, u16),
    first: Vec<u8>,
    last: VecDeque<u8>,
    /// Bytes written before the ones in `last`.
    older: u64,
    /// The program closed its terminal and still runs: nothing more comes.
    closed: bool,
    /// The viewer used last, and when it was.
    here: Option<u64>,
    typed: Option<Instant>,
    /// When the output that goes on now began, and when the last of it came.
    burst: Option<(Instant, Instant)>,
    /// Whether that is long enough to call it writing, and since when that is so.
    writing: bool,
    at: u64,
    /// What the program said about itself.
    report: Option<Report>,
    /// How it ended, and until when its last output is waited for.
    ended: Option<([u8; 2], Instant)>,
    /// When it is killed, once told to end.
    kill_at: Option<Instant>,
}

impl Held {
    fn keep(&mut self, bytes: &[u8]) {
        if self.first.len() < FIRST {
            let n = bytes.len().min(FIRST - self.first.len());
            self.first.extend_from_slice(&bytes[..n]);
        }
        let over = (self.last.len() + bytes.len()).saturating_sub(KEPT);
        self.last.drain(..over);
        self.older += over as u64;
        if self.last.capacity() < KEPT {
            // All of it at once: the system gives the memory only as it is filled, and growing
            // step by step would leave the smaller copies behind.
            self.last.reserve_exact(KEPT - self.last.len());
        }
        self.last.extend(bytes);
    }

    /// The start of its output and the last of it, as one stream.
    fn replay(&self) -> Vec<u8> {
        let first = self.first.len().min(self.older as usize);
        let mut all = self.first[..first].to_vec();
        let (a, b) = self.last.as_slices();
        all.extend_from_slice(a);
        all.extend_from_slice(b);
        all
    }

    /// It wrote something just now: whether that makes it a program that is writing.
    fn wrote(&mut self) -> bool {
        let now = Instant::now();
        match &mut self.burst {
            Some((first, last)) if now - *last < QUIET => {
                *last = now;
                let began = !self.writing && now - *first >= STEADY;
                if began {
                    self.writing = true;
                    self.at = ago(*first);
                }
                began
            }
            burst => {
                let echo = self.typed.is_some_and(|t| now - t < ECHO);
                *burst = (!echo).then_some((now, now));
                false
            }
        }
    }

    /// When a program that is writing is quiet, if nothing more comes.
    fn quiet_at(&self) -> Option<Instant> {
        self.burst.filter(|_| self.writing).map(|(_, last)| last + QUIET)
    }

    /// The person used it: whether that answers what it waits for.
    fn used(&mut self) -> bool {
        self.typed = Some(Instant::now());
        match &mut self.report {
            Some(r) if !r.answered => {
                r.answered = true;
                true
            }
            _ => false,
        }
    }

    /// Keys on to the program, as many as it takes now.
    fn flush(&mut self) {
        let fd = &self.fd;
        if !self.keys.flush(|b| Ok(rustix::io::write(fd, b)?)) {
            self.keys.0.clear();
        }
    }

    fn runner(&self) -> u32 {
        self.runner.as_raw_nonzero().get() as u32
    }

    /// The program itself: what has the foreground of its terminal, once its runner gave it.
    fn program(&self) -> Pid {
        rustix::termios::tcgetpgrp(&self.fd).unwrap_or(self.runner)
    }

    fn signal(&self, signal: Signal) {
        let _ = kill_process_group(self.program(), signal);
    }

    /// Go on after stopping, which the runner does for both.
    fn go_on(&self) {
        let _ = kill_process_group(self.runner, Signal::CONT);
    }

    fn resize(&mut self, size: (u16, u16)) -> bool {
        if size == self.size {
            return false;
        }
        self.size = size;
        let _ = self.master.resize(pty_size(size));
        true
    }
}

fn pty_size((rows, cols): (u16, u16)) -> PtySize {
    PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }
}

struct Holder {
    options: Options,
    conns: Vec<Conn>,
    held: Vec<Held>,
    next: u64,
    /// Something the watchers do not know yet.
    news: bool,
}

/// `at` in milliseconds since 1970.
fn ago(at: Instant) -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    now.saturating_sub(at.elapsed()).as_millis() as u64
}

/// Hold sessions until the last one ends. `ready` is called once callers are listened to.
pub fn serve(options: Options, ready: impl FnOnce()) -> std::io::Result<()> {
    // One holder a socket: a second one waits for the first, which is about to end.
    let lock = std::fs::File::create(options.socket.with_extension("lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
    let _ = std::fs::remove_file(&options.socket);
    let mask = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o177));
    let listener = UnixListener::bind(&options.socket);
    rustix::process::umask(mask);
    let listener = listener?;
    listener.set_nonblocking(true)?;
    let (mut children, wake) = UnixStream::pair()?;
    children.set_nonblocking(true)?;
    signal_hook::low_level::pipe::register(signal_hook::consts::SIGCHLD, wake)?;
    ready();

    let mut h = Holder { options, conns: Vec::new(), held: Vec::new(), next: 1, news: false };
    let mut unused = Some(Instant::now() + UNUSED);
    let mut buf = vec![0u8; TURN];
    loop {
        let now = Instant::now();
        h.expire(now);
        // What this changed is told before the wait, which may be long.
        h.tell_watchers();
        if !h.held.is_empty() {
            unused = None;
        }
        // Who only watches does not keep it here.
        if h.held.is_empty() && h.conns.iter().all(|c| c.watches) && unused.is_none_or(|at| at <= now) {
            let _ = std::fs::remove_file(&h.options.socket);
            return Ok(());
        }
        let deadline = h.deadline().into_iter().chain(unused).min();
        let timeout = deadline.map(|at| {
            let left = at.saturating_duration_since(now);
            Timespec { tv_sec: left.as_secs() as _, tv_nsec: left.subsec_nanos() as _ }
        });

        // A descriptor that hung up is always ready, so one nothing is wanted from is left out.
        let wanted: Vec<(&Held, PollFlags)> = h
            .held
            .iter()
            .map(|s| {
                let mut want = PollFlags::empty();
                want.set(PollFlags::IN, !s.closed && !h.blocked(s));
                want.set(PollFlags::OUT, !s.closed && !s.keys.0.is_empty());
                (s, want)
            })
            .filter(|(_, want)| !want.is_empty())
            .collect();
        let mut fds = vec![
            PollFd::new(&listener, PollFlags::IN),
            PollFd::new(&children, PollFlags::IN),
        ];
        for (s, want) in &wanted {
            fds.push(PollFd::new(&s.fd, *want));
        }
        for c in &h.conns {
            let mut want = PollFlags::IN;
            want.set(PollFlags::OUT, !c.out.0.is_empty());
            fds.push(PollFd::new(&c.stream, want));
        }
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
        let ready: Vec<bool> = fds.iter().map(|f| !f.revents().is_empty()).collect();
        drop(fds);

        let (sessions, conns) = ready[2..].split_at(wanted.len());
        let sessions: Vec<u64> = wanted
            .iter()
            .zip(sessions)
            .filter(|((_, want), ready)| **ready && want.contains(PollFlags::IN))
            .map(|((s, _), _)| s.id)
            .collect();
        let conns: Vec<u64> =
            h.conns.iter().zip(conns).filter(|(_, r)| **r).map(|(c, _)| c.id).collect();
        // Keys before output: a key pressed during a flood is not made to wait for it.
        for id in conns {
            h.heard(id, &mut buf);
        }
        for s in &mut h.held {
            s.flush();
        }
        for id in sessions {
            h.written(id, &mut buf);
        }
        if ready[1] {
            while matches!(children.read(&mut buf), Ok(n) if n > 0) {}
            h.reap();
        }
        if ready[0] {
            while let Ok((stream, _)) = listener.accept() {
                // The system's 8 KB on macOS would make the holder and a window take turns.
                let _ = rustix::net::sockopt::set_socket_send_buffer_size(&stream, 256 * 1024);
                if stream.set_nonblocking(true).is_ok() {
                    let id = h.id();
                    h.conns.push(Conn {
                        id,
                        stream,
                        frames: Frames::default(),
                        out: Queue::default(),
                        behind: None,
                        gone: false,
                        closing: false,
                        allowed: false,
                        watches: false,
                        view: None,
                    });
                }
            }
        }
        h.sweep();
        h.tell_watchers();
        if unused.is_some_and(|at| at <= Instant::now()) {
            unused = None;
        }
    }
}

impl Holder {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn session(&mut self, id: u64) -> Option<&mut Held> {
        self.held.iter_mut().find(|s| s.id == id)
    }

    fn viewers(&self, session: u64) -> impl Iterator<Item = &Conn> {
        self.conns
            .iter()
            .filter(move |c| !c.gone && c.view.as_ref().is_some_and(|v| v.session == session))
    }

    fn tell(&mut self, session: u64, kind: u8, data: &[u8]) {
        for c in &mut self.conns {
            if c.view.as_ref().is_some_and(|v| v.session == session) {
                c.send(kind, data);
            }
        }
    }

    /// Whether a viewer is so far behind that the program waits for it.
    fn blocked(&self, s: &Held) -> bool {
        s.ended.is_none() && self.viewers(s.id).any(|c| c.behind.is_some())
    }

    /// When something is due that no descriptor will tell of.
    fn deadline(&self) -> Option<Instant> {
        let behind = self.conns.iter().filter_map(|c| {
            let v = c.view.as_ref()?;
            let others = self.viewers(v.session).count() > 1;
            c.behind.filter(|_| others || c.closing).map(|at| at + PATIENCE)
        });
        let held = self.held.iter().flat_map(|s| [s.ended.map(|e| e.1), s.kill_at]).flatten();
        // Nobody asks, so nobody has to be woken for it.
        let watched = self.conns.iter().any(|c| c.watches);
        let quiet = self.held.iter().filter(|_| watched).filter_map(Held::quiet_at);
        behind.chain(held).chain(quiet).min()
    }

    fn expire(&mut self, now: Instant) {
        let late: Vec<u64> = self
            .conns
            .iter()
            .filter(|c| c.behind.is_some_and(|at| at + PATIENCE <= now))
            .filter(|c| {
                c.closing
                    || c.view.as_ref().is_some_and(|v| self.viewers(v.session).count() > 1)
            })
            .map(|c| c.id)
            .collect();
        for c in &mut self.conns {
            c.gone |= late.contains(&c.id);
        }
        for s in &mut self.held {
            if s.kill_at.is_some_and(|at| at <= now) {
                s.kill_at = None;
                s.signal(Signal::KILL);
            }
            if s.quiet_at().is_some_and(|at| at <= now) {
                s.writing = false;
                s.at = s.burst.take().map_or(s.at, |(_, last)| ago(last));
                self.news = true;
            }
        }
        let over: Vec<u64> = self
            .held
            .iter()
            .filter(|s| s.ended.is_some_and(|e| e.1 <= now))
            .map(|s| s.id)
            .collect();
        for id in over {
            self.finish(id);
        }
        self.sweep();
    }

    /// Forget the viewers that left, and let a session follow whoever is still there.
    fn sweep(&mut self) {
        for c in &mut self.conns {
            c.gone |= c.closing && c.out.0.is_empty();
        }
        let left: Vec<(u64, u64)> = self
            .conns
            .iter()
            .filter(|c| c.gone)
            .filter_map(|c| c.view.as_ref().map(|v| (v.session, c.id)))
            .collect();
        self.conns.retain(|c| !c.gone);
        self.news |= !left.is_empty();
        for (session, conn) in left {
            let next = self.viewers(session).last().map(|c| c.id);
            if let Some(s) = self.session(session)
                && s.here == Some(conn)
            {
                s.here = None;
                if let Some(next) = next {
                    self.take_over(session, next);
                }
            }
        }
    }

    fn tell_watchers(&mut self) {
        if !std::mem::take(&mut self.news) || !self.conns.iter().any(|c| c.watches) {
            return;
        }
        let all = proto::encode_seen(&self.seen());
        for c in self.conns.iter_mut().filter(|c| c.watches) {
            c.send(proto::CHANGED, &all);
        }
    }

    /// `conn` is the viewer used now: the program has its size, and a window that was here stops
    /// drawing.
    fn take_over(&mut self, session: u64, conn: u64) {
        let Some((size, place)) = self
            .conns
            .iter()
            .find(|c| c.id == conn)
            .and_then(|c| c.view.as_ref())
            .map(|v| (v.size, v.place.clone()))
        else {
            return;
        };
        let Some(s) = self.session(session) else { return };
        let before = s.here.replace(conn);
        if before == Some(conn) {
            return;
        }
        let resized = s.resize(size);
        let replay = s.replay();
        if resized {
            self.tell(session, proto::SIZED, &proto::size(size.0, size.1));
        }
        for c in &mut self.conns {
            if !c.view.as_ref().is_some_and(|v| v.session == session && v.window) {
                continue;
            }
            if c.id == conn {
                c.send(proto::SIZED, &proto::size(size.0, size.1));
                c.send(proto::REPLAY, &replay);
                c.send(proto::HERE, b"");
            } else {
                c.send(proto::ELSEWHERE, place.as_bytes());
            }
        }
    }

    /// The program wrote something: it is kept, and goes to everyone.
    fn written(&mut self, id: u64, buf: &mut [u8]) {
        let Some(s) = self.session(id) else { return };
        let (mut n, mut over, mut waits) = (0, false, 0);
        while n < buf.len() {
            match rustix::io::read(&s.fd, &mut buf[n..]) {
                Ok(0) => over = true,
                Ok(got) => {
                    n += got;
                    waits = 0;
                    continue;
                }
                Err(rustix::io::Errno::INTR) => continue,
                // A terminal gives 1 KB at a time on macOS. A program that filled that is
                // writing much, and what it writes next is there in a moment: sent on together
                // it costs a tenth.
                Err(rustix::io::Errno::AGAIN) if n >= 1024 && waits < WAITS => {
                    waits += 1;
                    continue;
                }
                Err(rustix::io::Errno::AGAIN) => {}
                Err(_) => over = true,
            }
            break;
        }
        s.keep(&buf[..n]);
        let ended = s.ended.is_some();
        if n > 0 {
            let began = s.wrote();
            self.news |= began;
            for c in &mut self.conns {
                // A window whose session is used elsewhere draws nothing.
                if c.view.as_ref().is_some_and(|v| {
                    v.session == id && (!v.window || here(&self.held, id) == Some(c.id))
                }) {
                    c.send(proto::OUTPUT, &buf[..n]);
                }
            }
        }
        if over {
            if ended {
                self.finish(id);
            } else {
                // It ended, or it closed its terminal and goes on without one.
                if let Some(s) = self.session(id) {
                    s.closed = true;
                }
                self.reap();
            }
        }
    }

    /// Look at every program for one that ended or stopped itself.
    fn reap(&mut self) {
        let mut stopped = Vec::new();
        for s in self.held.iter_mut().filter(|s| s.ended.is_none()) {
            let Ok(Some((_, status))) =
                waitpid(Some(s.runner), WaitOptions::NOHANG | WaitOptions::UNTRACED)
            else {
                continue;
            };
            if status.stopped() {
                stopped.push(s.id);
                continue;
            }
            let how = match (status.exit_status(), status.terminating_signal()) {
                (Some(code), _) => [0, code as u8],
                (None, Some(signal)) => [1, signal as u8],
                (None, None) => continue,
            };
            s.ended = Some((how, Instant::now() + if s.closed { Duration::ZERO } else { LAST_WORDS }));
            s.kill_at = None;
        }
        for id in stopped {
            let here = here(&self.held, id);
            match self.conns.iter_mut().find(|c| Some(c.id) == here) {
                Some(c) if c.view.as_ref().is_some_and(|v| v.window) => {
                    c.send(proto::STOPPED, b"");
                }
                // There is no shell to give back.
                _ => {
                    if let Some(s) = self.session(id) {
                        s.go_on();
                    }
                }
            }
        }
    }

    fn finish(&mut self, id: u64) {
        let Some(at) = self.held.iter().position(|s| s.id == id) else {
            return;
        };
        let s = self.held.remove(at);
        self.news = true;
        let how = s.ended.map_or([1, 9], |e| e.0);
        for c in &mut self.conns {
            if c.view.as_ref().is_some_and(|v| v.session == id) {
                c.send(proto::ENDED, &how);
                c.closing = true;
            }
        }
    }

    /// Whatever a caller sent.
    fn heard(&mut self, id: u64, buf: &mut [u8]) {
        let Some(c) = self.conns.iter_mut().find(|c| c.id == id) else {
            return;
        };
        c.flush();
        match c.stream.read(buf) {
            Ok(0) => c.gone = true,
            Ok(n) => c.frames.push(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => return,
            Err(_) => c.gone = true,
        }
        while let Some(c) = self.conns.iter_mut().find(|c| c.id == id && !c.gone && !c.closing) {
            let (kind, data) = match c.frames.take() {
                Ok(Some((kind, data))) => (kind, data.to_vec()),
                Ok(None) => return,
                Err(_) => {
                    c.gone = true;
                    return;
                }
            };
            self.asked(id, kind, &data);
        }
    }

    fn asked(&mut self, id: u64, kind: u8, data: &[u8]) {
        let Some(at) = self.conns.iter().position(|c| c.id == id) else {
            return;
        };
        if let Some(session) = self.conns[at].view.as_ref().map(|v| v.session) {
            return self.used(at, session, kind, data);
        }
        match kind {
            proto::HELLO => {
                if self.may_not(&self.conns[at].stream) {
                    self.conns[at].refuse("only a person can use the sessions held here");
                } else {
                    self.conns[at].allowed = true;
                    self.conns[at].send(proto::READY, &[proto::VERSION]);
                }
            }
            proto::REPORT => {
                let chain = sys::peer(&self.conns[at].stream).map(sys::chain).unwrap_or_default();
                let its = chain.iter().find_map(|p| self.held.iter().position(|s| s.runner() == *p));
                match (its, Report::decode(data)) {
                    (Some(its), Some(r)) => {
                        let s = &mut self.held[its];
                        let r = Report { at: ago(Instant::now()), answered: false, ..r };
                        s.report = Some(r.after(s.report.as_ref()));
                        self.news = true;
                        self.conns[at].send(proto::DONE, b"");
                    }
                    _ => self.conns[at].refuse("not in a held session"),
                }
            }
            _ if !self.conns[at].allowed => self.conns[at].refuse("say HELLO first"),
            proto::WATCH => {
                self.conns[at].watches = true;
                let all = proto::encode_seen(&self.seen());
                self.conns[at].send(proto::CHANGED, &all);
            }
            proto::LIST => {
                let all = proto::encode_sessions(&self.list());
                self.conns[at].send(proto::SESSIONS, &all);
            }
            proto::START => match Start::decode(data).ok_or("not understood".to_owned()) {
                Ok(start) => match self.start(&start) {
                    Ok((session, name)) => {
                        self.conns[at].view = Some(View {
                            session,
                            window: true,
                            place: "the window it was opened in".into(),
                            size: (start.rows, start.cols),
                        });
                        self.conns[at].send(proto::STARTED, name.as_bytes());
                        if let Some(s) = self.session(session) {
                            s.here = Some(id);
                        }
                    }
                    Err(why) => self.conns[at].refuse(&why),
                },
                Err(why) => self.conns[at].refuse(&why),
            },
            proto::JOIN => {
                let Some(join) = Join::decode(data) else {
                    return self.conns[at].refuse("not understood");
                };
                let Some(s) = self.held.iter().find(|s| s.name == join.name) else {
                    return self.conns[at].refuse(&format!("no session {}", join.name));
                };
                let (session, size, alone) = (s.id, s.size, s.here.is_none());
                let replay = s.replay();
                let c = &mut self.conns[at];
                c.view = Some(View {
                    session,
                    window: false,
                    place: join.place,
                    size: (join.rows, join.cols),
                });
                c.send(proto::STARTED, join.name.as_bytes());
                c.send(proto::SIZED, &proto::size(size.0, size.1));
                c.send(proto::REPLAY, &replay);
                self.news = true;
                if alone {
                    self.take_over(session, id);
                }
            }
            proto::END => {
                let name = String::from_utf8_lossy(data).into_owned();
                match self.held.iter_mut().find(|s| s.name == name) {
                    Some(s) => {
                        s.signal(Signal::HUP);
                        // One that stopped itself hears of it only once it goes on.
                        s.go_on();
                        s.kill_at = Some(Instant::now() + END_WAIT);
                        self.conns[at].send(proto::DONE, b"");
                    }
                    None => self.conns[at].refuse(&format!("no session {name}")),
                }
            }
            _ => {}
        }
    }

    /// A viewer's keys, size, or return to the foreground.
    fn used(&mut self, at: usize, session: u64, kind: u8, data: &[u8]) {
        let id = self.conns[at].id;
        let is_here = here(&self.held, session) == Some(id);
        if kind == proto::INPUT && !only_reports(data) {
            let answers = self.session(session).is_some_and(Held::used);
            self.news |= answers;
        }
        match kind {
            proto::INPUT if is_here => {
                if let Some(s) = self.session(session) {
                    s.keys.0.extend(data);
                    s.flush();
                }
            }
            // What a terminal says by itself is no use of it, and has been answered already.
            proto::INPUT if only_reports(data) => {}
            proto::INPUT => {
                self.take_over(session, id);
                // The key that brings a window back is not meant for the program: the window
                // did not show what it would do.
                let window = self.conns[at].view.as_ref().is_some_and(|v| v.window);
                if !window && let Some(s) = self.session(session) {
                    s.keys.0.extend(data);
                }
            }
            proto::SIZE => {
                let Some(size) = proto::size_of(data) else { return };
                if let Some(v) = self.conns[at].view.as_mut() {
                    v.size = size;
                }
                if is_here && self.session(session).is_some_and(|s| s.resize(size)) {
                    self.tell(session, proto::SIZED, &proto::size(size.0, size.1));
                }
            }
            proto::CONTINUE => {
                if let Some(s) = self.session(session) {
                    s.go_on();
                }
            }
            _ => {}
        }
    }

    /// A process under a held program or a worker is an agent's, not the person's.
    fn may_not(&self, stream: &UnixStream) -> bool {
        let Some(pid) = sys::peer(stream) else {
            return true;
        };
        if (self.options.is_daemon)(pid) {
            return false;
        }
        sys::chain(pid)[1..]
            .iter()
            .any(|p| self.held.iter().any(|s| s.runner() == *p) || (self.options.is_daemon)(*p))
    }

    fn start(&mut self, start: &Start) -> Result<(u64, String), String> {
        use std::os::unix::ffi::OsStringExt;
        let os = |b: &Vec<u8>| OsString::from_vec(b.clone());
        if start.argv.is_empty() {
            return Err("no program".into());
        }
        if !start.cwd.is_dir() {
            return Err(format!("no folder {}", start.cwd.display()));
        }
        let mut cmd = CommandBuilder::from_argv(
            self.options.runner.iter().cloned().chain(start.argv.iter().map(os)).collect(),
        );
        cmd.cwd(&start.cwd);
        cmd.env_clear();
        for pair in start.env.chunks_exact(2) {
            cmd.env(os(&pair[0]), os(&pair[1]));
        }
        cmd.umask(Some(start.umask as _));
        let size = (start.rows, start.cols);
        let pair = native_pty_system().openpty(pty_size(size)).map_err(|e| e.to_string())?;
        let fd = pair
            .master
            .as_raw_fd()
            .ok_or_else(|| "no terminal".to_owned())
            .and_then(|fd| sys::copy(fd).map_err(|e| e.to_string()))?;
        let flags = rustix::fs::fcntl_getfl(fd.as_fd()).map_err(|e| e.to_string())?;
        rustix::fs::fcntl_setfl(fd.as_fd(), flags | rustix::fs::OFlags::NONBLOCK)
            .map_err(|e| e.to_string())?;
        let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        let runner = child
            .process_id()
            .and_then(|p| Pid::from_raw(p as i32))
            .ok_or("the program did not start")?;
        let folder = start.cwd.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = free_name(folder.as_deref().unwrap_or(""), |n| {
            self.held.iter().any(|s| s.name == n) || start.taken.iter().any(|t| t == n)
        });
        let id = self.id();
        self.held.push(Held {
            id,
            name: name.clone(),
            program: os(&start.argv[0]).to_string_lossy().into_owned(),
            cwd: start.cwd.to_string_lossy().into_owned(),
            runner,
            since: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            master: pair.master,
            fd,
            keys: Queue::default(),
            size,
            first: Vec::new(),
            last: VecDeque::new(),
            older: 0,
            closed: false,
            here: None,
            typed: None,
            burst: None,
            writing: false,
            at: ago(Instant::now()),
            report: None,
            ended: None,
            kill_at: None,
        });
        self.news = true;
        Ok((id, name))
    }

    fn seen(&self) -> Vec<Seen> {
        let of = |(s, session): (&Held, Listed)| Seen {
            session,
            runner: s.runner(),
            writing: s.writing,
            at: s.at,
            report: s.report.clone(),
        };
        self.held.iter().zip(self.list()).map(of).collect()
    }

    fn list(&self) -> Vec<Listed> {
        self.held
            .iter()
            .map(|s| {
                let is_window = |c: &&Conn| c.view.as_ref().is_some_and(|v| v.window);
                let windows = self.viewers(s.id).filter(is_window).count();
                Listed {
                    name: s.name.clone(),
                    program: s.program.clone(),
                    cwd: s.cwd.clone(),
                    pid: s.program().as_raw_nonzero().get() as u32,
                    since: s.since,
                    window: windows > 0,
                    viewers: (self.viewers(s.id).count() - windows) as u32,
                }
            })
            .collect()
    }
}

fn here(held: &[Held], session: u64) -> Option<u64> {
    held.iter().find(|s| s.id == session)?.here
}

/// A name to type: the folder's, with a number when it is taken.
fn free_name(folder: &str, taken: impl Fn(&str) -> bool) -> String {
    let words: String = folder
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '_' || c == '.' { c } else { '-' })
        .collect();
    let base = match words.trim_matches(['-', '.']) {
        "" => "session",
        some => some,
    };
    (1..)
        .map(|n| if n == 1 { base.to_owned() } else { format!("{base}-{n}") })
        .find(|n| !taken(n))
        .unwrap_or_default()
}

/// Whether these are only things a terminal sends by itself: answers to questions about its
/// colors, cursor or abilities, focus coming and going, and the mouse moving.
fn only_reports(mut b: &[u8]) -> bool {
    while !b.is_empty() {
        let Some(rest) = b.strip_prefix(b"\x1b") else {
            return false;
        };
        b = match rest.first() {
            // OSC, DCS and APC run to BEL or ST.
            Some(b']' | b'P' | b'_') => {
                let end = rest.iter().position(|c| *c == 0x07).map(|i| i + 1);
                let st = rest.windows(2).position(|w| w == b"\x1b\\").map(|i| i + 2);
                match end.into_iter().chain(st).min() {
                    Some(i) => &rest[i..],
                    None => return true,
                }
            }
            Some(b'[') => {
                let Some(i) = rest[1..].iter().position(|c| (0x40..=0x7e).contains(c)) else {
                    return false;
                };
                let (args, last) = (&rest[1..=i], rest[1 + i]);
                let report = match last {
                    b'I' | b'O' => args.is_empty(),
                    // `ESC [ 1 ; 5 R` is also F3 with Ctrl; no program here asks to be woken by it.
                    b'R' | b'c' | b'n' | b't' | b'y' => !args.is_empty(),
                    // The answer about the keyboard, or a key let go.
                    b'u' => args.starts_with(b"?") || args.ends_with(b":3"),
                    // The mouse moving with no button down.
                    b'M' | b'm' => args.starts_with(b"<35;"),
                    _ => false,
                };
                if !report {
                    return false;
                }
                &rest[2 + i..]
            }
            _ => return false,
        };
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_the_folders() {
        assert_eq!(free_name("My App", |_| false), "my-app");
        assert_eq!(free_name("web", |n| n == "web" || n == "web-2"), "web-3");
        assert_eq!(free_name("", |_| false), "session");
        assert_eq!(free_name("..", |_| false), "session");
    }

    #[test]
    fn a_terminals_own_answers_are_no_keys() {
        for report in [
            &b"\x1b[?62;4c"[..],
            b"\x1b[24;80R",
            b"\x1b[I",
            b"\x1b[O",
            b"\x1b[?1u",
            b"\x1b[97;1:3u",
            b"\x1b]11;rgb:0000/0000/0000\x1b\\",
            b"\x1b]11;rgb:0000/0000/0000\x07\x1b[?62c",
            b"\x1bP>|Rex 1\x1b\\",
            b"\x1b[<35;10;4M",
        ] {
            assert!(only_reports(report), "{:?}", String::from_utf8_lossy(report));
        }
        for key in [
            &b"a"[..],
            b"\r",
            b"\x1b",
            b"\x1b[A",
            b"\x1b[97;5u",
            b"\x1b[200~hi\x1b[201~",
            b"\x1b[<0;10;4M",
            b"\x1b[Ia",
        ] {
            assert!(!only_reports(key), "{:?}", String::from_utf8_lossy(key));
        }
    }
}
