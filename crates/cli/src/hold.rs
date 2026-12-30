//! `fleetos hold claude`: the person's own agent in their own window, kept by the holder so it
//! can be joined elsewhere and outlives the window (specs/held-sessions.md). Runs before any
//! async runtime is made: it is in the way of every `claude`.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use fleetos_daemon::{Paths, restart};
use fleetos_holder::client::{self, Client, Place};
use fleetos_holder::proto::{self, Session};
use fleetos_holder::window::{self, Not};
use serde_json::json;

/// What an agent's shell has in its environment.
const AGENTS: [&str; 4] = ["CLAUDECODE", "FLEETOS_MANAGED", "FLEETOS_WORKER", "CODEX_SANDBOX"];

/// `claude` with one of these first is a command that does its work and ends.
const CLAUDE_COMMANDS: [&str; 26] = [
    "accept-program", "agents", "attach", "auth", "auto-mode", "doctor", "gateway", "import",
    "install", "kill", "logs", "mcp", "plugin", "plugins", "purge", "respawn", "rm", "setup-token",
    "stop", "ultrareview", "update", "upgrade", "help", "config", "login", "logout",
];
const CLAUDE_FLAGS: [&str; 8] =
    ["-p", "--print", "-h", "--help", "-v", "--version", "--bg", "--background"];

/// Where the holders of this computer are, and which one is this build's.
fn place(paths: &Paths) -> Place {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    crate::VERSION.hash(&mut h);
    // A local build replaced by another says the same version.
    if let Ok(m) = std::env::current_exe().and_then(std::fs::metadata) {
        use std::os::unix::fs::MetadataExt;
        (m.len(), m.ino(), m.modified().ok()).hash(&mut h);
    }
    // The keychain a login over ssh sees is not the one a window sees, and what a holder
    // starts has the holder's.
    let ssh = cfg!(target_os = "macos") && std::env::var_os("SSH_CONNECTION").is_some();
    let build = format!("{:08x}{}", h.finish() as u32, if ssh { "-ssh" } else { "" });
    Place { dir: paths.home.join("held"), build }
}

/// Whether this call is for a person at a terminal who could want the session elsewhere.
fn for_a_person(program: &OsStr, args: &[OsString]) -> bool {
    if AGENTS.iter().any(|v| std::env::var_os(v).is_some()) {
        return false;
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return false;
    }
    if Path::new(program).file_name() != Some(OsStr::new("claude")) {
        return true;
    }
    let is = |all: &[&str], a: &OsString| all.iter().any(|x| a == x);
    !args.first().is_some_and(|a| is(&CLAUDE_COMMANDS, a))
        && !args.iter().take_while(|a| *a != "--").any(|a| is(&CLAUDE_FLAGS, a))
}

pub fn hold(program: OsString, args: Vec<OsString>) -> ExitCode {
    if for_a_person(&program, &args) {
        let not = match Paths::from_env() {
            Ok(paths) => {
                let argv =
                    std::iter::once(&program).chain(&args).map(|a| a.clone().into_vec()).collect();
                match std::env::current_exe() {
                    Ok(exe) => {
                        let mut start = Command::new(exe);
                        start.arg("holder").env("FLEETOS_HOME", &paths.home).stderr(Stdio::null());
                        match window::run(place(&paths), start, argv) {
                            Ok(code) => return ExitCode::from(code),
                            Err(not) => not,
                        }
                    }
                    Err(e) => Not::Holder(e.to_string()),
                }
            }
            Err(e) => Not::Holder(e.to_string()),
        };
        if let Not::Holder(why) = not {
            eprintln!("fleetos: this session cannot be joined from elsewhere ({why})");
        }
    }
    // The program itself, in place of this process.
    let err = Command::new(&program).args(&args).exec();
    eprintln!("{}: {err}", program.to_string_lossy());
    ExitCode::from(if err.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 })
}

/// `fleetos holder`: started by the first `fleetos hold`. The process that was started starts
/// another in a session of its own and ends, so the holder is no window's child.
pub fn holder(serve: bool, run: Vec<OsString>) -> ExitCode {
    if !run.is_empty() {
        return ExitCode::from(fleetos_holder::run(&run));
    }
    let start = || -> std::io::Result<()> {
        let paths = Paths::from_env()?;
        if !serve {
            let _ = rustix::process::setsid();
            let log = std::fs::File::create(paths.home.join("held").join("holder.log"))?;
            Command::new(std::env::current_exe()?)
                .args(["holder", "--serve"])
                .current_dir("/")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(log)
                .spawn()?;
            return Ok(());
        }
        let options = fleetos_holder::Options {
            socket: place(&paths).socket(),
            runner: vec![std::env::current_exe()?.into(), "holder".into(), "--".into()],
            is_daemon: Box::new(move |pid| restart::recorded(&paths, pid).is_some()),
        };
        fleetos_holder::serve(options, || {
            let mut out = std::io::stdout();
            let _ = out.write_all(b"+").and_then(|()| out.flush());
            if let Ok(null) = std::fs::File::open("/dev/null") {
                let _ = rustix::stdio::dup2_stdout(&null);
            }
        })
    };
    match start() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => crate::fail(e),
    }
}

/// `fleetos held`: the sessions that can be joined.
pub fn list(as_json: bool) -> ExitCode {
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => return crate::fail(e),
    };
    let (all, silent) = client::sessions(&place(&paths));
    let all: Vec<Session> = all.into_iter().map(|(_, s)| s).collect();
    for (socket, why) in &silent {
        eprintln!("fleetos: the sessions behind {} are missing here: {why}", socket.display());
    }
    if as_json {
        let rows: Vec<_> = all
            .iter()
            .map(|s| {
                json!({ "name": s.name, "program": s.program, "cwd": s.cwd, "pid": s.pid,
                        "since": s.since, "window": s.window, "viewers": s.viewers })
            })
            .collect();
        println!("{}", json!(rows));
        return ExitCode::SUCCESS;
    }
    if all.is_empty() && !silent.is_empty() {
        return ExitCode::FAILURE;
    }
    if all.is_empty() {
        println!("No sessions. Start one with `fleetos hold claude`, or make every `claude` one with `fleetos shell install`.");
        return ExitCode::SUCCESS;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let rows: Vec<[String; 5]> = all
        .iter()
        .map(|s| {
            let folder = match s.cwd.strip_prefix(&home) {
                Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
                    format!("~{rest}")
                }
                _ => s.cwd.clone(),
            };
            let program = s.program.rsplit('/').next().unwrap_or(&s.program).to_owned();
            let place = match (s.window, s.viewers) {
                (true, 0) => "in its window".to_owned(),
                (true, _) => "in its window and elsewhere".to_owned(),
                (false, 0) => "window closed, still running".to_owned(),
                (false, _) => "joined elsewhere".to_owned(),
            };
            [s.name.clone(), program, folder, ago(now.saturating_sub(s.since)), place]
        })
        .collect();
    let head = ["Name", "Program", "Folder", "Opened", "Where"].map(str::to_owned);
    let width = |i: usize| {
        std::iter::once(&head).chain(&rows).map(|r| unicode_width::UnicodeWidthStr::width(r[i].as_str())).max()
    };
    let widths: Vec<usize> = (0..5).map(|i| width(i).unwrap_or(0)).collect();
    for row in std::iter::once(&head).chain(&rows) {
        let mut line = String::new();
        for (cell, w) in row.iter().zip(&widths) {
            line.push_str(cell);
            let used = unicode_width::UnicodeWidthStr::width(cell.as_str());
            line.push_str(&" ".repeat(w - used + 2));
        }
        println!("{}", line.trim_end());
    }
    println!("\nJoin one with `fleetos attach <name>`, end one with `fleetos held end <name>`.");
    ExitCode::SUCCESS
}

fn ago(s: u64) -> String {
    match s {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

/// `fleetos held end <name>`: as closing its terminal used to.
pub fn end(name: &str) -> ExitCode {
    let done = Paths::from_env().map_err(|e| e.to_string()).and_then(|paths| {
        let mut c = find(&paths, name).ok_or_else(|| format!("no session {name}; see `fleetos held`"))?;
        match c.ask(proto::END, name.as_bytes()) {
            Ok((proto::DONE, _)) => Ok(()),
            Ok((_, why)) => Err(String::from_utf8_lossy(&why).into_owned()),
            Err(e) => Err(e.to_string()),
        }
    });
    match done {
        Ok(()) => {
            println!("{name} was told to end");
            ExitCode::SUCCESS
        }
        Err(e) => crate::fail(e),
    }
}

/// `fleetos report`: what the program of a held session says of itself. The holder finds the
/// session by this process, so none can speak for another. Outside one it does nothing, and it
/// never fails: it stands in an agent's hooks, which run everywhere.
pub fn report(state: &str, title: String, message: String, resume: String) -> ExitCode {
    let report = proto::Report { state: state.into(), title, message, resume, ..Default::default() };
    if let Ok(paths) = Paths::from_env() {
        for socket in place(&paths).sockets() {
            if client::report(&socket, &report).is_ok_and(|told| told) {
                break;
            }
        }
    }
    ExitCode::SUCCESS
}

/// A connection to the holder that has the session of this name.
pub fn find(paths: &Paths, name: &str) -> Option<Client> {
    client::sessions(&place(paths))
        .0
        .into_iter()
        .find(|(_, s)| s.name == name)
        .and_then(|(socket, _)| Client::connect(&socket).ok())
}
