//! The wire between the holder and its viewers: frames of a kind, a 4-byte length and the data.
//!
//! A holder of an older build runs until its last session ends, so a newer client talks to it:
//! kinds are only ever added, and `HELLO` and `READY` carry the version.

use std::path::PathBuf;

pub const VERSION: u8 = 2;

/// To the holder: the first frame, `[version]`, answered by `READY`.
pub const HELLO: u8 = 1;
/// A `Start`: run a program, and be its window.
pub const START: u8 = 2;
/// A `Join`: be a viewer of a session that runs.
pub const JOIN: u8 = 3;
/// Which sessions there are, answered by `SESSIONS`.
pub const LIST: u8 = 4;
/// Keys.
pub const INPUT: u8 = 5;
/// The viewer's size: rows and columns, 2 bytes each.
pub const SIZE: u8 = 6;
/// The window is back in the foreground: a program that stopped itself goes on.
pub const CONTINUE: u8 = 7;
/// End the session of this name, as closing its terminal would.
pub const END: u8 = 8;
/// Be told of every session now and at each change, by `CHANGED`. Since version 2.
pub const WATCH: u8 = 9;
/// A `Report` by a process of a held session, about that session. The only frame such a process
/// may send, so it comes without `HELLO`; answered by `DONE` or `REFUSED`. Since version 2.
pub const REPORT: u8 = 10;

/// From the holder.
pub const READY: u8 = 64;
/// The session's name, after `START` and `JOIN`.
pub const STARTED: u8 = 65;
/// Why not, in words. The connection closes after it.
pub const REFUSED: u8 = 66;
pub const SESSIONS: u8 = 67;
/// What the program wrote.
pub const OUTPUT: u8 = 68;
/// What it wrote until now, to draw the screen from.
pub const REPLAY: u8 = 69;
/// The size the program's terminal has now.
pub const SIZED: u8 = 70;
/// This viewer is the one used last (empty), or where the session is used instead (text).
pub const HERE: u8 = 71;
pub const ELSEWHERE: u8 = 72;
/// The program stopped itself (Ctrl-Z).
pub const STOPPED: u8 = 73;
/// `[0, code]` or `[1, signal]`.
pub const ENDED: u8 = 74;
/// The answer to `END` and `REPORT`.
pub const DONE: u8 = 75;
/// Every session, as `Seen`.
pub const CHANGED: u8 = 76;

/// No frame is longer: arguments and environment together are at most 1 MB on every system here.
const LONGEST: usize = 16 * 1024 * 1024;

pub fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + data.len());
    f.push(kind);
    f.extend((data.len() as u32).to_be_bytes());
    f.extend_from_slice(data);
    f
}

pub fn size(rows: u16, cols: u16) -> Vec<u8> {
    let mut d = rows.max(1).to_be_bytes().to_vec();
    d.extend(cols.max(1).to_be_bytes());
    d
}

pub fn size_of(data: &[u8]) -> Option<(u16, u16)> {
    let d: [u8; 4] = data.try_into().ok()?;
    Some((
        u16::from_be_bytes([d[0], d[1]]).max(1),
        u16::from_be_bytes([d[2], d[3]]).max(1),
    ))
}

/// Bytes as they arrive, taken out as whole frames.
#[derive(Default)]
pub struct Frames {
    buf: Vec<u8>,
    at: usize,
}

impl Frames {
    pub fn push(&mut self, bytes: &[u8]) {
        if self.at > 0 {
            self.buf.drain(..self.at);
            self.at = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// What has arrived and is not yet a whole frame, for a reader of its own.
    pub fn rest(&mut self) -> Vec<u8> {
        let rest = self.buf.split_off(self.at);
        *self = Frames::default();
        rest
    }

    /// The next whole frame. An error is a peer that does not speak this protocol.
    pub fn take(&mut self) -> Result<Option<(u8, &[u8])>, &'static str> {
        let left = &self.buf[self.at..];
        let Some(head) = left.first_chunk::<5>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if len > LONGEST {
            return Err("a frame too long");
        }
        if left.len() < 5 + len {
            return Ok(None);
        }
        let from = self.at + 5;
        self.at = from + len;
        Ok(Some((head[0], &self.buf[from..from + len])))
    }
}

/// Fields one after another, each with its length: what a program is started with is bytes, not
/// always text.
#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn put(&mut self, field: &[u8]) -> &mut Self {
        self.0.extend((field.len() as u32).to_be_bytes());
        self.0.extend_from_slice(field);
        self
    }

    fn num(&mut self, n: u64) -> &mut Self {
        self.0.extend(n.to_be_bytes());
        self
    }

    fn list(&mut self, all: &[Vec<u8>]) -> &mut Self {
        self.num(all.len() as u64);
        for one in all {
            self.put(one);
        }
        self
    }
}

struct In<'a>(&'a [u8]);

impl In<'_> {
    fn take(&mut self) -> Option<Vec<u8>> {
        let (len, rest) = self.0.split_first_chunk::<4>()?;
        let (field, rest) = rest.split_at_checked(u32::from_be_bytes(*len) as usize)?;
        self.0 = rest;
        Some(field.to_vec())
    }

    fn text(&mut self) -> Option<String> {
        self.take().map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    fn num(&mut self) -> Option<u64> {
        let (n, rest) = self.0.split_first_chunk::<8>()?;
        self.0 = rest;
        Some(u64::from_be_bytes(*n))
    }

    fn list(&mut self) -> Option<Vec<Vec<u8>>> {
        (0..self.num()?).map(|_| self.take()).collect()
    }
}

/// A program to run, with what its window has.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Start {
    pub argv: Vec<Vec<u8>>,
    /// Name and value by turns.
    pub env: Vec<Vec<u8>>,
    pub cwd: PathBuf,
    pub umask: u32,
    pub rows: u16,
    pub cols: u16,
    /// Names other holders have given.
    pub taken: Vec<String>,
}

impl Start {
    pub fn encode(&self) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        let mut o = Out::default();
        o.list(&self.argv)
            .list(&self.env)
            .put(self.cwd.as_os_str().as_bytes())
            .num(u64::from(self.umask))
            .put(&size(self.rows, self.cols))
            .list(&self.taken.iter().map(|t| t.clone().into_bytes()).collect::<Vec<_>>());
        o.0
    }

    pub fn decode(data: &[u8]) -> Option<Start> {
        use std::os::unix::ffi::OsStringExt;
        let mut i = In(data);
        let (argv, env) = (i.list()?, i.list()?);
        let cwd = PathBuf::from(std::ffi::OsString::from_vec(i.take()?));
        let umask = i.num()? as u32;
        let (rows, cols) = size_of(&i.take()?)?;
        let taken = i.list()?;
        Some(Start {
            argv,
            env,
            cwd,
            umask,
            rows,
            cols,
            taken: taken.iter().map(|t| String::from_utf8_lossy(t).into_owned()).collect(),
        })
    }
}

/// A viewer of a session. `place` is how the others are told where it is used.
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub name: String,
    pub place: String,
    pub rows: u16,
    pub cols: u16,
}

impl Join {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out::default();
        o.put(self.name.as_bytes()).put(self.place.as_bytes()).put(&size(self.rows, self.cols));
        o.0
    }

    pub fn decode(data: &[u8]) -> Option<Join> {
        let mut i = In(data);
        let (name, place) = (i.text()?, i.text()?);
        let (rows, cols) = size_of(&i.take()?)?;
        Some(Join { name, place, rows, cols })
    }
}

/// A session as `LIST` tells it.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub name: String,
    pub program: String,
    pub cwd: String,
    pub pid: u32,
    /// Seconds since 1970.
    pub since: u64,
    /// Whether its window is open, and how many other viewers it has.
    pub window: bool,
    pub viewers: u32,
}

impl Session {
    fn put(&self, o: &mut Out) {
        o.put(self.name.as_bytes())
            .put(self.program.as_bytes())
            .put(self.cwd.as_bytes())
            .num(u64::from(self.pid))
            .num(self.since)
            .num(u64::from(self.window))
            .num(u64::from(self.viewers));
    }

    fn take(i: &mut In) -> Option<Session> {
        Some(Session {
            name: i.text()?,
            program: i.text()?,
            cwd: i.text()?,
            pid: i.num()? as u32,
            since: i.num()?,
            window: i.num()? != 0,
            viewers: i.num()? as u32,
        })
    }
}

pub fn encode_sessions(all: &[Session]) -> Vec<u8> {
    let mut o = Out::default();
    o.num(all.len() as u64);
    all.iter().for_each(|s| s.put(&mut o));
    o.0
}

pub fn decode_sessions(data: &[u8]) -> Option<Vec<Session>> {
    let mut i = In(data);
    (0..i.num()?).map(|_| Session::take(&mut i)).collect()
}

/// What a program says about itself with `fleetos report`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    /// `working`, `waiting` or `done`.
    pub state: String,
    pub title: String,
    pub message: String,
    /// The command that opens this session again after it ended.
    pub resume: String,
    /// Milliseconds since 1970, set by the holder; and whether the person has typed since.
    pub at: u64,
    pub answered: bool,
}

/// No part of a report is longer.
const REPORT_MAX: usize = 4000;

impl Report {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out::default();
        self.put(&mut o);
        o.0
    }

    pub fn decode(data: &[u8]) -> Option<Report> {
        Report::take(&mut In(data))
    }

    fn put(&self, o: &mut Out) {
        for text in [&self.state, &self.title, &self.message, &self.resume] {
            o.put(text.as_bytes());
        }
        o.num(self.at).num(u64::from(self.answered));
    }

    fn take(i: &mut In) -> Option<Report> {
        let mut text = || {
            let t: String = i.text()?.chars().filter(|c| !c.is_control() || *c == '\n').take(REPORT_MAX).collect();
            Some(t)
        };
        let (state, title, message, resume) = (text()?, text()?, text()?, text()?);
        Some(Report { state, title, message, resume, at: i.num()?, answered: i.num()? != 0 })
    }

    /// This report after `before`: a title or command said once stays until another is said.
    pub fn after(mut self, before: Option<&Report>) -> Report {
        if let Some(b) = before {
            for (own, old) in [(&mut self.title, &b.title), (&mut self.resume, &b.resume)] {
                if own.is_empty() {
                    own.clone_from(old);
                }
            }
        }
        self
    }
}

/// A session as `WATCH` tells it.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub session: Session,
    /// The process the program was started under, which stays the same while it lives.
    pub runner: u32,
    /// Whether its program is writing now, and since when that is so, in milliseconds since 1970.
    pub writing: bool,
    pub at: u64,
    pub report: Option<Report>,
}

pub fn encode_seen(all: &[Seen]) -> Vec<u8> {
    let mut o = Out::default();
    o.num(all.len() as u64);
    for s in all {
        s.session.put(&mut o);
        o.num(u64::from(s.runner)).num(u64::from(s.writing)).num(s.at);
        o.num(u64::from(s.report.is_some()));
        if let Some(r) = &s.report {
            r.put(&mut o);
        }
    }
    o.0
}

pub fn decode_seen(data: &[u8]) -> Option<Vec<Seen>> {
    let mut i = In(data);
    (0..i.num()?)
        .map(|_| {
            Some(Seen {
                session: Session::take(&mut i)?,
                runner: i.num()? as u32,
                writing: i.num()? != 0,
                at: i.num()?,
                report: if i.num()? != 0 { Some(Report::take(&mut i)?) } else { None },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_program_starts_with_is_kept_as_bytes() {
        let s = Start {
            argv: vec![b"sh".to_vec(), vec![0xff, 0x00, b'a']],
            env: vec![b"A".to_vec(), vec![0xfe], b"EMPTY".to_vec(), vec![]],
            cwd: "/tmp/a b".into(),
            umask: 0o027,
            rows: 24,
            cols: 80,
            taken: vec!["web".into()],
        };
        assert_eq!(Start::decode(&s.encode()), Some(s.clone()));
        let whole = s.encode();
        assert!((0..whole.len()).all(|n| Start::decode(&whole[..n]).is_none()));
    }

    #[test]
    fn what_a_watcher_is_told_comes_back_whole() {
        let session = Session {
            name: "web".into(),
            program: "/bin/x".into(),
            cwd: "/tmp".into(),
            pid: 3,
            since: 4,
            window: true,
            viewers: 1,
        };
        let first = Report { state: "waiting".into(), title: "Fix it".into(), message: "May I?\x1b[2J".into(), ..Report::default() };
        let told = Report::decode(&first.encode()).expect("report");
        assert_eq!(told.message, "May I?[2J", "nothing a terminal would act on");
        let next = Report { state: "done".into(), ..Report::default() }.after(Some(&told));
        assert_eq!((next.title.as_str(), next.message.as_str()), ("Fix it", ""));
        let seen = Seen { session, runner: 2, writing: true, at: 9, report: Some(next) };
        let all = vec![Seen { report: None, ..seen.clone() }, seen];
        assert_eq!(decode_seen(&encode_seen(&all)), Some(all));
    }

    #[test]
    fn frames_come_out_whole_however_they_arrive() {
        let mut wire = frame(OUTPUT, b"hello");
        wire.extend(frame(HERE, b""));
        let mut f = Frames::default();
        let mut got = Vec::new();
        for b in wire {
            f.push(&[b]);
            while let Some((k, d)) = f.take().expect("frame") {
                got.push((k, d.to_vec()));
            }
        }
        assert_eq!(got, [(OUTPUT, b"hello".to_vec()), (HERE, vec![])]);
        f.push(&[1, 0xff, 0, 0, 0]);
        assert!(f.take().is_err());
    }
}
