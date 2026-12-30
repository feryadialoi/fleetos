//! Reaching a holder: the one of this build, started when it is not there, and those of older
//! builds, which keep their sessions until these end.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::proto::{self, Frames, Session, frame};

/// A holder that says nothing for this long is taken as stuck.
pub const PATIENCE: Duration = Duration::from_millis(500);

/// Where this computer's holders listen, and which one this build uses.
#[derive(Debug, Clone)]
pub struct Place {
    pub dir: PathBuf,
    pub build: String,
}

impl Place {
    pub fn socket(&self) -> PathBuf {
        self.dir.join(format!("{}.sock", self.build))
    }

    /// Every holder's socket, this build's first.
    pub fn sockets(&self) -> Vec<PathBuf> {
        let own = self.socket();
        let mut all: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "sock"))
            .collect();
        all.sort_by_key(|p| (*p != own, p.clone()));
        all
    }
}

/// A connection a holder has answered on.
pub struct Client {
    pub stream: UnixStream,
    pub frames: Frames,
}

impl Client {
    pub fn connect(socket: &Path) -> std::io::Result<Client> {
        let stream = UnixStream::connect(socket)?;
        let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&stream, 256 * 1024);
        stream.set_read_timeout(Some(PATIENCE))?;
        stream.set_write_timeout(Some(PATIENCE))?;
        let mut c = Client { stream, frames: Frames::default() };
        match c.ask(proto::HELLO, &[proto::VERSION])? {
            (proto::READY, _) => Ok(c),
            (_, why) => Err(std::io::Error::other(String::from_utf8_lossy(&why).into_owned())),
        }
    }

    pub fn send(&mut self, kind: u8, data: &[u8]) -> std::io::Result<()> {
        self.stream.write_all(&frame(kind, data))
    }

    /// Send one frame and wait for the next.
    pub fn ask(&mut self, kind: u8, data: &[u8]) -> std::io::Result<(u8, Vec<u8>)> {
        self.send(kind, data)?;
        self.answer()
    }

    pub fn answer(&mut self) -> std::io::Result<(u8, Vec<u8>)> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some((kind, data)) = self.frames.take().map_err(std::io::Error::other)? {
                return Ok((kind, data.to_vec()));
            }
            match self.stream.read(&mut buf)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => self.frames.push(&buf[..n]),
            }
        }
    }

    pub fn sessions(&mut self) -> std::io::Result<Vec<Session>> {
        let (_, data) = self.ask(proto::LIST, b"")?;
        proto::decode_sessions(&data).ok_or_else(|| std::io::Error::other("not understood"))
    }
}

/// Tell the holder at `socket` what the session this process is in says of itself: whether this
/// process is in one of its sessions.
pub fn report(socket: &Path, report: &proto::Report) -> std::io::Result<bool> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut c = Client { stream, frames: Frames::default() };
    Ok(c.ask(proto::REPORT, &report.encode())?.0 == proto::DONE)
}

/// Sessions, each with the socket of the holder it is in.
type Sessions = Vec<(PathBuf, Session)>;

/// Every session on this computer, and the holders that are there and did not say theirs.
pub fn sessions(place: &Place) -> (Sessions, Vec<(PathBuf, std::io::Error)>) {
    sessions_at(place.sockets())
}

fn sessions_at(sockets: Vec<PathBuf>) -> (Sessions, Vec<(PathBuf, std::io::Error)>) {
    let (mut all, mut silent) = (Vec::new(), Vec::new());
    for socket in sockets {
        match Client::connect(&socket).and_then(|mut c| c.sessions()) {
            Ok(got) => all.extend(got.into_iter().map(|s| (socket.clone(), s))),
            Err(e) if missing(&e) => {}
            Err(e) => silent.push((socket, e)),
        }
    }
    (all, silent)
}

/// Whether a connection failed because no holder is there, not because it refused or is stuck.
fn missing(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    // One about to end closes on whoever came too late.
    matches!(e.kind(), NotFound | ConnectionRefused | UnexpectedEof | ConnectionReset | BrokenPipe)
}

/// This build's holder, started by running `start` (`fleetos holder`) when none listens, and the
/// names that holders of other builds have given.
pub fn ensure(place: &Place, start: &mut Command) -> std::io::Result<(Client, Vec<String>)> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&place.dir)?;
    let own = place.socket();
    let others = place.sockets().into_iter().filter(|p| *p != own).collect();
    let taken = sessions_at(others).0.into_iter().map(|(_, s)| s.name).collect();
    match Client::connect(&own) {
        Ok(c) => return Ok((c, taken)),
        Err(e) if !missing(&e) => return Err(e),
        Err(_) => {}
    }
    // Two windows opened at once start one holder.
    let lock = std::fs::File::create(own.with_extension("start"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
    match Client::connect(&own) {
        Ok(c) => return Ok((c, taken)),
        Err(e) if !missing(&e) => return Err(e),
        Err(_) => {}
    }
    let mut child = start.stdin(Stdio::null()).stdout(Stdio::piped()).process_group(0).spawn()?;
    // It writes one byte when it listens, and closes this without one when it cannot.
    let mut said = child.stdout.take().ok_or(std::io::ErrorKind::BrokenPipe)?;
    let _ = child.wait();
    said.read_exact(&mut [0u8])?;
    Ok((Client::connect(&own)?, taken))
}
