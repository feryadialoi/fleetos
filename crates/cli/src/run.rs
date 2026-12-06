//! `fleetos run -- <command>`: run a command and say only how it went. A build or a test suite
//! prints thousands of lines that an agent pays for in tokens on every later turn; this prints
//! pass or fail, the exit code and the time, the lines that look like failures and the last
//! few, and keeps the whole output in a file to read when those are not enough. No model runs.

use std::io::Write;
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

/// Lines that say something failed, as test runners, compilers and shells word it.
const FAILING: [&str; 12] = [
    "error", "failed", "failure", "panicked", "fatal", "exception", "traceback", "assert",
    "✗", "✕", "not ok", "fail:",
];

/// Lines that only count failures, which the summary already says: `0 failed`, `failures: 0`.
fn says_none_failed(lower: &str) -> bool {
    ["0 failed", "failed: 0", "failures: 0", "0 failures", "0 errors", "errors: 0"]
        .iter()
        .any(|zero| lower.contains(zero))
}

pub fn looks_failing(line: &str) -> bool {
    let lower = line.to_lowercase();
    FAILING.iter().any(|w| lower.contains(w)) && !says_none_failed(&lower)
}

/// The summary of a run: its status line, the failing lines (at most `keep`, each once) and the
/// last `tail` lines.
pub fn summary(command: &str, code: Option<i32>, secs: f64, output: &str, keep: usize, tail: usize, log: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let passed = code == Some(0);
    let status = match code {
        Some(c) => format!("exit {c}"),
        None => "killed by a signal".to_owned(),
    };
    let mut out = format!(
        "{} ({status}) in {secs:.1}s: {command}\n",
        if passed { "PASS" } else { "FAIL" }
    );
    let mut seen = std::collections::HashSet::new();
    let failing: Vec<&str> = lines
        .iter()
        .map(|l| l.trim_end())
        .filter(|l| looks_failing(l) && seen.insert(*l))
        .collect();
    if !passed && !failing.is_empty() {
        let shown = failing.len().min(keep);
        out.push_str(&format!(
            "failing lines ({shown} of {}, from {} lines):\n",
            failing.len(),
            lines.len()
        ));
        for l in &failing[..shown] {
            out.push_str(&format!("  {l}\n"));
        }
    }
    let from = lines.len().saturating_sub(tail);
    if !lines.is_empty() {
        out.push_str("last lines:\n");
        for l in &lines[from..] {
            out.push_str(&format!("  {}\n", l.trim_end()));
        }
    }
    out.push_str(&format!("whole output: {log}\n"));
    out
}

pub fn run(command: Vec<String>, keep: usize, tail: usize) -> ExitCode {
    if command.is_empty() {
        return crate::fail("fleetos run -- <command>: no command given");
    }
    // One argument is a shell line, as an agent writes it; several are the words of one.
    let line = if command.len() == 1 {
        command[0].clone()
    } else {
        shell_words(&command)
    };
    let started = Instant::now();
    let output = Command::new("sh")
        .args(["-c", &format!("{line} 2>&1")])
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Ok(o) => o,
        Err(e) => return crate::fail(format!("cannot run sh: {e}")),
    };
    let secs = started.elapsed().as_secs_f64();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let log = std::env::temp_dir().join(format!(
        "fleetos-run-{}-{}.log",
        std::process::id(),
        time::OffsetDateTime::now_utc().unix_timestamp()
    ));
    let saved = std::fs::File::create(&log).and_then(|mut f| f.write_all(text.as_bytes()));
    let log_text = match saved {
        Ok(()) => log.display().to_string(),
        Err(e) => format!("(not kept: {e})"),
    };
    let code = output.status.code();
    print!("{}", summary(&line, code, secs, &text, keep, tail, &log_text));
    match code {
        Some(0) => ExitCode::SUCCESS,
        Some(c) => ExitCode::from(u8::try_from(c).unwrap_or(1)),
        None => ExitCode::FAILURE,
    }
}

/// The words of a command as one shell line, each quoted where it needs to be.
fn shell_words(words: &[String]) -> String {
    words
        .iter()
        .map(|w| {
            let plain = !w.is_empty()
                && w.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
            if plain {
                w.clone()
            } else {
                format!("'{}'", w.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_run_keeps_its_failing_lines_and_its_end_and_a_passing_one_only_its_end() {
        let mut output = String::new();
        for i in 0..500 {
            output.push_str(&format!("test case_{i} ... ok\n"));
        }
        output.push_str("test parser::heredoc ... FAILED\n");
        output.push_str("thread 'parser::heredoc' panicked at src/policy.rs:12: assertion failed\n");
        output.push_str("test parser::heredoc ... FAILED\n");
        output.push_str("test result: FAILED. 500 passed; 1 failed\n");
        let s = summary("cargo test", Some(101), 12.34, &output, 40, 3, "/tmp/x.log");
        assert!(s.starts_with("FAIL (exit 101) in 12.3s: cargo test\n"), "{s}");
        assert!(s.contains("failing lines (3 of 3, from 504 lines):"), "{s}");
        assert!(s.contains("  thread 'parser::heredoc' panicked"), "{s}");
        assert!(!s.contains("case_3 "), "{s}");
        assert!(s.ends_with("whole output: /tmp/x.log\n"), "{s}");
        assert!(s.lines().count() < 15, "{s}");

        let ok = summary("cargo test", Some(0), 1.0, "running 2 tests\ntest result: ok. 2 passed; 0 failed\n", 40, 3, "/tmp/y.log");
        assert!(ok.starts_with("PASS (exit 0)"), "{ok}");
        assert!(!ok.contains("failing lines"), "{ok}");
        assert!(!looks_failing("test result: ok. 2 passed; 0 failed"));
    }

    #[test]
    fn words_become_one_quoted_shell_line() {
        let words = ["grep", "-n", "a b", "it's", "src/"].map(String::from);
        assert_eq!(shell_words(&words), "grep -n 'a b' 'it'\\''s' src/");
    }
}
