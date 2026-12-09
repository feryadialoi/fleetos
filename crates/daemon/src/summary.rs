//! How a command went, in few lines: pass or fail, the exit code and the time, the lines that
//! look like failures and the last few, and where the whole output is kept. `fleetos run`
//! prints it for agents; a schedule that runs a command records it (DESIGN.md section 16.30).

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
