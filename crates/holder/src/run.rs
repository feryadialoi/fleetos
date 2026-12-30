//! The process between the holder and a program: in the program's terminal it is what the shell
//! was. A program that stops itself with SIGTSTP (Ctrl-Z in Claude Code) only stops when
//! something in its own session, but not in its process group, waits for it; else the system
//! drops the signal and it hangs, waiting to be continued.

use std::ffi::OsString;
use std::process::Command;

use rustix::process::{Pid, Signal, WaitOptions, getpid, kill_process, kill_process_group, waitpid};

/// Run `argv` in the foreground of this terminal, stop when it stops, and end as it ends.
/// Returns the exit code when it is not to be ended by a signal.
pub fn run(argv: &[OsString]) -> u8 {
    let Some((program, args)) = argv.split_first() else {
        return 2;
    };
    let mut cmd = Command::new(program);
    cmd.args(args);
    crate::sys::in_the_foreground(&mut cmd);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {e}", program.to_string_lossy());
            return if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 };
        }
    };
    let Some(pid) = Pid::from_raw(child.id() as i32) else {
        return 1;
    };
    loop {
        let status = match waitpid(Some(pid), WaitOptions::UNTRACED) {
            Ok(Some((_, status))) => status,
            Err(rustix::io::Errno::INTR) | Ok(None) => continue,
            Err(_) => return 1,
        };
        if status.stopped() {
            // The holder sees this one stop, and continues it when the person is back.
            let _ = kill_process(getpid(), Signal::STOP);
            let _ = kill_process_group(pid, Signal::CONT);
        } else if let Some(code) = status.exit_status() {
            return code as u8;
        } else if let Some(signal) = status.terminating_signal() {
            for same in [Signal::HUP, Signal::INT, Signal::TERM, Signal::KILL] {
                if same.as_raw() == signal {
                    let _ = kill_process(getpid(), same);
                }
            }
            return 128u8.saturating_add(signal as u8);
        }
    }
}
