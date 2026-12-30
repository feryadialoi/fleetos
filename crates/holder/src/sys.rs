//! What no safe crate here offers: a borrowed PTY descriptor, a process's parent, and a child
//! that is in the foreground from its start.
#![allow(unsafe_code)]

use std::os::fd::{BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

/// A copy of `fd`, which its owner keeps open during the call.
pub fn copy(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: the caller's PTY master owns `fd` and outlives this borrow.
    unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()
}

/// Give `cmd` a process group of its own and its terminal's foreground before it runs: done from
/// here afterwards, it could read the terminal too early and be stopped for it.
pub fn in_the_foreground(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: only calls that are allowed between fork and exec, on memory of this function.
    unsafe {
        cmd.pre_exec(|| {
            let mut ttou: libc::sigset_t = std::mem::zeroed();
            let mut before: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut ttou);
            libc::sigaddset(&mut ttou, libc::SIGTTOU);
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Taking the foreground from outside it stops a process that does not block this.
            libc::sigprocmask(libc::SIG_BLOCK, &ttou, &mut before);
            let taken = libc::tcsetpgrp(0, libc::getpid());
            let error = std::io::Error::last_os_error();
            libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
            if taken == -1 { Err(error) } else { Ok(()) }
        });
    }
}

/// The process on the other end of `stream`.
pub fn peer(stream: &UnixStream) -> Option<u32> {
    #[cfg(target_os = "macos")]
    let pid = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::LocalPeerPid).ok()?;
    #[cfg(not(target_os = "macos"))]
    let pid = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .ok()?
        .pid();
    u32::try_from(pid).ok()
}

#[cfg(target_os = "macos")]
fn parent(pid: u32) -> Option<u32> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the buffer is `size` bytes, and every bit pattern of the struct is valid.
    let (got, info) = unsafe {
        let got = libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (got, info.assume_init())
    };
    (got == size).then_some(info.pbi_ppid)
}

#[cfg(not(target_os = "macos"))]
fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (name) state ppid`: the name may hold spaces and brackets.
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// `pid` and the processes above it, nearest first, up to the first one.
pub fn chain(pid: u32) -> Vec<u32> {
    let mut all = vec![pid];
    while let Some(p) = all.last().and_then(|p| parent(*p)) {
        if p <= 1 || all.contains(&p) {
            break;
        }
        all.push(p);
    }
    all
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_chain_goes_through_the_parent() {
        let me = std::process::id();
        assert_eq!(super::chain(me)[..2], [me, std::os::unix::process::parent_id()]);
    }
}
