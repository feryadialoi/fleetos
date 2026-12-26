//! Shared build directories (specs/night-shift.md R-006): a night's agents find `cargo` as a
//! small script that waits for one of a few warm directories, so disk grows with those and not
//! with the agents.

use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use clap::Args;
use fleetos_night::Settings;

#[derive(Args)]
pub struct SlotArgs {
    #[arg(long)]
    dir: PathBuf,
    #[arg(long)]
    count: usize,
    #[arg(long)]
    max_gb: u64,
    /// The directory of the script itself, left out of PATH for the real program.
    #[arg(long)]
    shim: PathBuf,
    #[arg(long)]
    env: Vec<String>,
    #[arg(last = true)]
    command: Vec<String>,
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Write the scripts into `bin`, one for each command that builds.
pub fn write_shims(bin: &Path, exe: &Path, slots: &Path, set: &Settings) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin)?;
    std::fs::create_dir_all(slots)?;
    for c in &set.slot_commands {
        let env: String = set.slot_env.iter().map(|e| format!(" --env {}", quote(e))).collect();
        let at = |p: &Path| quote(&p.display().to_string());
        let script = format!(
            "#!/bin/sh\nexec {} night slot --dir {} --count {} --max-gb {} --shim {}{env} -- {} \"$@\"\n",
            at(exe), at(slots), set.slots.max(1), set.slot_max_gb, at(bin), quote(c)
        );
        let path = bin.join(c);
        std::fs::write(&path, script)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Lock a free directory of the few, waiting for one.
fn take(args: &SlotArgs) -> std::io::Result<(PathBuf, File)> {
    let mut said = false;
    loop {
        for n in 0..args.count {
            let dir = args.dir.join(n.to_string());
            std::fs::create_dir_all(&dir)?;
            let lock = File::options().create(true).truncate(false).write(true).open(dir.join("lock"))?;
            match lock.try_lock() {
                Ok(()) => return Ok((dir, lock)),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        if !said {
            said = true;
            let _ = writeln!(std::io::stderr(), "waiting for a shared build directory");
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// GB free where `dir` is, or nothing when the system does not say.
pub fn free_gb(dir: &Path) -> Option<u64> {
    let s = rustix::fs::statvfs(dir).ok()?;
    Some((s.f_bavail * s.f_frsize) >> 30)
}

fn size(dir: &Path) -> u64 {
    let Ok(all) = std::fs::read_dir(dir) else { return 0 };
    all.flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Make the tree this build runs in newer than anything another clone left in `slot`. Cargo names
/// a workspace's own crates by their place in it, the same in every clone, and tells old from new
/// by time: without this a clone gets another clone's crate, and tests that crate.
fn claim(slot: &Path) -> std::io::Result<()> {
    let git = |args: &[&str]| Command::new("git").args(args).stderr(std::process::Stdio::null()).output();
    let top = git(&["rev-parse", "--show-toplevel"])?;
    let top = String::from_utf8_lossy(&top.stdout).trim().to_string();
    let last = slot.join("tree");
    if top.is_empty() || std::fs::read_to_string(&last).is_ok_and(|l| l == top) {
        return Ok(());
    }
    // Forgotten first: a claim cut short is made again.
    let _ = std::fs::remove_file(&last);
    let files = git(&["-C", &top, "ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
    let now = std::time::SystemTime::now();
    for f in files.stdout.split(|b| *b == 0).filter(|f| !f.is_empty()) {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(&top).join(std::ffi::OsStr::from_bytes(f));
        if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            File::options().append(true).open(&path)?.set_modified(now)?;
        }
    }
    std::fs::write(last, top)
}

pub fn run(args: &SlotArgs) -> ExitCode {
    let Some((program, rest)) = args.command.split_first() else {
        return crate::fail("nothing to run");
    };
    // The real program is the next one on the path. `cargo test` runs programs that call cargo
    // again: those find the real one, and do not wait for the slot this very run holds.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let kept: Vec<PathBuf> = std::env::split_paths(&path).filter(|p| *p != args.shim).collect();
    let path = std::env::join_paths(kept).unwrap_or(path);
    let (dir, _held) = match take(args) {
        Ok(t) => t,
        Err(e) => return crate::fail(e),
    };
    let target = dir.join("target");
    // Every clone leaves builds of its own: emptied now and then, not grown until the disk is
    // full. Measured each tenth use, as it walks the directory.
    let uses = dir.join("uses");
    let n: u64 = std::fs::read_to_string(&uses).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
    let _ = std::fs::write(&uses, n.to_string());
    if n.is_multiple_of(10) && size(&target) > args.max_gb.saturating_mul(1 << 30) {
        let _ = std::fs::remove_dir_all(&target);
    }
    if let Err(e) = claim(&dir) {
        // Rather a slow build than one of someone else's code.
        let _ = writeln!(std::io::stderr(), "building from nothing: {e}");
        let _ = std::fs::remove_dir_all(&target);
    }
    let mut c = Command::new(program);
    c.args(rest).env("PATH", path);
    for e in &args.env {
        c.env(e, &target);
    }
    match c.status() {
        Ok(s) => {
            use std::os::unix::process::ExitStatusExt;
            let code = s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0));
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Err(e) => crate::fail(format!("{program}: {e}")),
    }
}
