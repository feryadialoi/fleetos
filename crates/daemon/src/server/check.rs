//! The done check of a task, DESIGN.md section 9.6: a shell command that must exit 0.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// Characters of output kept from the end.
const TAIL: usize = 2000;

pub(super) struct Report {
    pub passed: bool,
    pub code: Option<i32>,
    /// The end of stdout and stderr, in the order they were written.
    pub output: String,
}

/// The check's process group. Dropping it kills whatever the check started and left running.
struct Group(u32);

impl Drop for Group {
    fn drop(&mut self) {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.0)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Run `sh -c command` in `cwd` as the worker `worker`, whose code it may well run, in that
/// worker's `jail` if it has one. Dropping the future stops the check. The output goes to the
/// scratch file `log` rather than a pipe, so a process left in the background cannot hold the
/// check open.
pub(super) async fn run(
    worker: &str,
    command: &str,
    cwd: &str,
    limit: Duration,
    log: &Path,
    jail: Option<&fleetos_workers::Jailed>,
    delegated: &super::identity::Delegated,
) -> Report {
    match start_and_wait(worker, command, cwd, limit, log, jail, delegated).await {
        Ok(report) => report,
        Err(e) => Report {
            passed: false,
            code: None,
            output: format!("cannot run the check: {e}"),
        },
    }
}

async fn start_and_wait(
    worker: &str,
    command: &str,
    cwd: &str,
    limit: Duration,
    log: &Path,
    jail: Option<&fleetos_workers::Jailed>,
    delegated: &super::identity::Delegated,
) -> std::io::Result<Report> {
    let write = File::options().create(true).append(true).open(log)?;
    let mut read = File::open(log)?;
    // Both handles stay usable, and nothing is left behind however the check ends.
    std::fs::remove_file(log)?;
    let argv = vec!["-c".to_owned(), command.to_owned()];
    let (program, argv) = fleetos_workers::Jailed::command(jail, "sh", argv);
    let mut child = tokio::process::Command::new(program)
        .args(argv)
        .current_dir(cwd)
        .env("PWD", cwd)
        // As in the worker process: the `fleetos` CLI acts as the worker, and `fleetos hook`
        // stays quiet (DESIGN.md sections 8 and 10).
        .env("FLEETOS_WORKER", worker)
        .env("FLEETOS_MANAGED", "1")
        .stdin(Stdio::null())
        .stdout(write.try_clone()?)
        .stderr(write)
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    // fleetosd runs it, but for the worker: the `fleetos` CLI in it is the worker.
    let _as_worker = delegated.hold(child.id(), worker);
    let group = child.id().map(Group);
    let status = tokio::time::timeout(limit, child.wait()).await;
    drop(group);
    let mut output = tail(&mut read)?;
    let (passed, code) = match status {
        Ok(status) => {
            let status = status?;
            (status.success(), status.code())
        }
        Err(_) => {
            let note = format!("\ncheck timed out after {}s", limit.as_secs());
            output = last_chars(&(output + &note), TAIL);
            (false, None)
        }
    };
    Ok(Report {
        passed,
        code,
        output,
    })
}

fn tail(file: &mut File) -> std::io::Result<String> {
    // A character is at most 4 bytes.
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(4 * TAIL as u64)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(last_chars(&String::from_utf8_lossy(&bytes), TAIL))
}

fn last_chars(s: &str, n: usize) -> String {
    let skip = s.chars().count().saturating_sub(n);
    s.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn check(command: &str, limit_s: u64) -> (Report, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().display().to_string();
        let log = dir.path().join("log");
        let limit = Duration::from_secs(limit_s);
        let report = run("claude.p.w1", command, &cwd, limit, &log, None, &Default::default()).await;
        assert!(!log.exists(), "the scratch file is gone");
        (report, dir)
    }

    #[tokio::test]
    async fn runs_in_the_cwd_and_keeps_both_streams_in_order() {
        let (r, dir) = check("touch here; echo one; echo two >&2; echo three", 10).await;
        assert!(r.passed);
        assert_eq!(r.code, Some(0));
        assert_eq!(r.output, "one\ntwo\nthree\n");
        assert!(dir.path().join("here").exists());
    }

    #[tokio::test]
    async fn runs_with_the_environment_of_the_worker() {
        let (r, _dir) = check("echo \"$FLEETOS_WORKER $FLEETOS_MANAGED\"", 10).await;
        assert_eq!(r.output, "claude.p.w1 1\n");
    }

    #[tokio::test]
    async fn a_non_zero_exit_fails_with_the_last_2000_characters() {
        let (r, _dir) = check(
            "i=0; while [ $i -lt 3000 ]; do printf é; i=$((i+1)); done; printf END; exit 7",
            30,
        )
        .await;
        assert!(!r.passed);
        assert_eq!(r.code, Some(7));
        assert_eq!(r.output.chars().count(), TAIL);
        assert!(r.output.ends_with("éEND"));
    }

    #[tokio::test]
    async fn a_timeout_kills_what_the_check_started() {
        let started = std::time::Instant::now();
        let (r, dir) = check("echo begun; (sleep 2; touch late) & sleep 30", 1).await;
        assert!(!r.passed);
        assert_eq!(r.code, None);
        assert_eq!(r.output, "begun\n\ncheck timed out after 1s");
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!dir.path().join("late").exists(), "the child survived");
    }

    #[tokio::test]
    async fn a_background_process_does_not_hold_the_check_open() {
        let started = std::time::Instant::now();
        let (r, _dir) = check("sleep 30 & echo ok", 20).await;
        assert!(r.passed);
        assert_eq!(r.output, "ok\n");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn dropping_the_check_stops_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().display().to_string();
        let log = dir.path().join("log");
        let delegated = Default::default();
        let running = run(
            "claude.p.w1",
            "(sleep 2; touch late) & sleep 30",
            &cwd,
            Duration::from_secs(60),
            &log,
            None,
            &delegated,
        );
        let _ = tokio::time::timeout(Duration::from_millis(500), running).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!dir.path().join("late").exists(), "the child survived");
    }
}
