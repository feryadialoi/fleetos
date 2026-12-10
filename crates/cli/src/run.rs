//! `fleetos run -- <command>`: run a command and say only how it went. A build or a test suite
//! prints thousands of lines that an agent pays for in tokens on every later turn; this prints
//! pass or fail, the exit code and the time, the lines that look like failures and the last
//! few, and keeps the whole output in a file to read when those are not enough. No model runs.

use std::io::Write;
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use fleetos_daemon::summary::summary;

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
    use fleetos_daemon::summary::looks_failing;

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
