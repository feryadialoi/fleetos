//! Runs a repository's tests, and reads what they said.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::crew::Stop;
use crate::jail::Jail;
use crate::{Result, Settings, SuiteFormat, SuiteRun};

/// Characters kept from the end of a failed run's output.
const TAIL: usize = 4000;

/// Most of a run's output that is kept, in bytes. A run that says more is not judged green, as
/// its end is missing.
const MOST: usize = 256 << 20;

/// How the engine runs commands over code that workers wrote.
#[derive(Debug, Clone)]
pub enum Runner {
    /// In a jail, which `exe jail` makes: `exe` is the fleetos binary.
    Jailed { exe: PathBuf, home: PathBuf, user: PathBuf },
    /// As it is. For this crate's tests, whose agents are scripts of its own.
    Open,
}

#[derive(Debug, Clone, Default)]
pub struct Ran {
    /// `None`: killed at its time limit, or by a signal.
    pub code: Option<i32>,
    pub output: String,
    pub seconds: u64,
    pub timed_out: bool,
}

/// Git settings, by environment, under which a commit never asks for a key: at night nobody can
/// type a passphrase, and the jail may hide the signing program. Added to those already there.
pub fn unsigned() -> Vec<(String, String)> {
    let n: usize = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    let mut env = vec![("GIT_CONFIG_COUNT".to_string(), (n + 2).to_string())];
    for (i, key) in ["commit.gpgsign", "tag.gpgsign"].iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{}", n + i), (*key).to_string()));
        env.push((format!("GIT_CONFIG_VALUE_{}", n + i), "false".to_string()));
    }
    env
}

impl Runner {
    /// Run `sh -c command` in `dir`, its builds in `build`, for at most `wall`.
    pub fn run(&self, command: &str, dir: &Path, build: &Path, set: &Settings, wall: Duration, stop: &Stop) -> Result<Ran> {
        std::fs::create_dir_all(build)?;
        // A pipe, as what was said can not be taken back or replaced there. A file could be.
        let (mut said, out) = std::io::pipe()?;
        let mut c = match self {
            Runner::Open => Command::new("sh"),
            Runner::Jailed { exe, home, user } => {
                let jail = Jail::for_suite(dir, build, home, user);
                let mut c = Command::new(exe);
                c.args(["jail", "--spec", &serde_json::to_string(&jail)?, "--", "sh"]);
                c
            }
        };
        c.arg("-c").arg(command).current_dir(dir).env("PWD", dir);
        for var in &set.slot_env {
            c.env(var, build.join("target"));
        }
        c.envs(unsigned());
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("FLEETOS_") {
                c.env_remove(k);
            }
        }
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let started = Instant::now();
        let mut child = c.stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out).spawn()?;
        // It has the pipe's other end, and would keep it open.
        drop(c);
        let kept: Arc<Mutex<Vec<u8>>> = Arc::default();
        let reader = {
            let kept = kept.clone();
            std::thread::spawn(move || {
                let mut part = [0; 1 << 16];
                while let Ok(n) = said.read(&mut part) {
                    if n == 0 {
                        break;
                    }
                    let mut kept = kept.lock().unwrap_or_else(|p| p.into_inner());
                    let room = MOST.saturating_sub(kept.len());
                    kept.extend_from_slice(&part[..n.min(room)]);
                }
            })
        };
        let mut timed_out = false;
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break Some(s);
            }
            timed_out = started.elapsed() > wall;
            if timed_out || stop.is_set() {
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // Whatever it left running goes too; in a jail, also what left the group.
        if let Some(pid) = i32::try_from(child.id()).ok().and_then(rustix::process::Pid::from_raw) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = child.wait();
        // Without a jail something may have got away and hold the pipe open.
        let from = Instant::now();
        while !reader.is_finished() && from.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = String::from_utf8_lossy(&kept.lock().unwrap_or_else(|p| p.into_inner())).into_owned();
        Ok(Ran { code: status.and_then(|s| s.code()), output, seconds: started.elapsed().as_secs(), timed_out })
    }
}

/// The tests a run named, by `<binary> <test>` for cargo, where `<binary>` tells apart those of
/// equal names in different crates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tests {
    pub passed: BTreeSet<String>,
    pub failed: BTreeSet<String>,
}

/// The test's own name in a key of [`Tests`].
pub fn bare(key: &str) -> &str {
    key.split_once(' ').map_or(key, |(_, t)| t)
}

pub fn parse(format: SuiteFormat, output: &str) -> Tests {
    let mut t = Tests::default();
    if format == SuiteFormat::Exit {
        return t;
    }
    let mut binary = String::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    // A test that prints while it runs has its result at the end of a later line.
    let mut open: Option<String> = None;
    for line in output.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Running ") {
            binary = binary_of(rest);
            // Cargo runs them in the same order each time.
            let nth = seen.entry(binary.clone()).or_default();
            *nth += 1;
            if *nth > 1 {
                binary = format!("{binary}#{nth}");
            }
            open = None;
        } else if let Some(krate) = l.strip_prefix("Doc-tests ") {
            binary = format!("doc:{krate}");
            open = None;
        }
        let (name, result) = match l.strip_prefix("test ").and_then(|r| r.split_once(" ... ")) {
            Some((name, result)) => (name.trim_end_matches(" - should panic").to_owned(), result),
            None => match open.take() {
                Some(name) => (name, l),
                None => continue,
            },
        };
        let key = format!("{binary} {name}");
        if result == "ok" || result.ends_with("ok") && !result.contains(' ') {
            t.passed.insert(key);
        } else if result.ends_with("FAILED") {
            t.failed.insert(key);
        } else if !result.starts_with("ignored") {
            open = Some(name);
        }
    }
    t
}

/// `unittests src/lib.rs (target/debug/deps/fleetos_daemon-0123)` as
/// `fleetos_daemon:src/lib.rs`, and with the crate before it where the path says it, as in
/// `target/debug/build/<crate>/<hash>/out/t-77`. The hash is left out: it changes with any
/// dependency.
fn binary_of(rest: &str) -> String {
    let (source, file) = rest.rsplit_once(" (").map_or(("", rest), |(s, p)| (s, p.trim_end_matches(')')));
    let source = source.strip_prefix("unittests ").unwrap_or(source);
    let mut up = file.rsplit('/');
    let name = up.next().unwrap_or(file);
    let name = name.rsplit_once('-').map_or(name, |(n, _)| n);
    let krate = match (up.next(), up.next(), up.next(), up.next()) {
        (Some("out"), Some(_), Some(krate), Some("build")) => format!("{krate}/"),
        _ => String::new(),
    };
    // A key ends at its first space.
    format!("{krate}{name}:{source}").replace(' ', "_")
}

/// A key as it was before it said the crate and the source file: `t one`.
fn short(key: &str) -> String {
    let (binary, test) = key.split_once(' ').unwrap_or(("", key));
    let name = if binary.starts_with("doc:") { binary } else { binary.split(':').next().unwrap_or(binary) };
    format!("{} {test}", name.rsplit('/').next().unwrap_or(name))
}

/// Whether a cargo run told all that happened in it. Each binary that began must have said how
/// its tests ended, in numbers that fit the lines above; one that crashed, or left before its
/// end, has not. And a run that did not exit well must have failed because of tests in `known`
/// and nothing else.
pub fn complete(output: &str, code: Option<i32>, known: &BTreeSet<String>) -> bool {
    /// `3 passed` in a result line.
    fn count(line: &str, what: &str) -> Option<usize> {
        line.split([';', '.']).find_map(|p| p.trim().strip_suffix(what)?.trim().parse().ok())
    }
    // Tests announced by the binary that runs now, and how many lines since say one passed.
    let mut open: Option<(usize, usize)> = None;
    // Binaries with failed tests, and those tests.
    let (mut red, mut fell) = (0, 0);
    let mut blamed: BTreeSet<&str> = BTreeSet::new();
    for line in output.lines() {
        let l = line.trim();
        let announced = l.strip_prefix("running ").and_then(|r| r.strip_suffix(" tests").or_else(|| r.strip_suffix(" test")));
        if let Some(n) = announced.and_then(|n| n.parse().ok()) {
            if open.replace((n, 0)).is_some() {
                return false;
            }
        } else if l.starts_with("Running ") && l.ends_with(')') || l.starts_with("Doc-tests ") {
            if open.is_some() {
                return false;
            }
        } else if let Some(result) = l.strip_prefix("test result: ") {
            let Some((n, passed)) = open.take() else { return false };
            let said = |what| count(result, what).unwrap_or(0);
            // A name may be lost in what a test printed, but none can be there that did not run.
            let fits = said("passed") + said("failed") + said("ignored") + said("measured") == n;
            if !fits || passed > said("passed") {
                return false;
            }
            red += usize::from(said("failed") > 0);
            fell += said("failed");
        } else if let Some((_, rest)) = l.split_once(" failed, to rerun pass `") {
            blamed.insert(rest.trim_end_matches('`'));
        } else if let Some((_, passed)) = open.as_mut().filter(|_| l.starts_with("test ") && l.ends_with(" ... ok")) {
            *passed += 1;
        }
    }
    let failed = parse(SuiteFormat::Cargo, output).failed;
    let named = failed.len() >= fell && blamed.len() <= red;
    let explained = !failed.is_empty() && named && failed.is_subset(known);
    open.is_none() && output.len() < MOST && (code == Some(0) || code.is_some() && explained)
}

/// What a run must be compared with: the tests known to fail before the night, and those that
/// must still be there.
#[derive(Debug, Clone, Default)]
pub struct Expect {
    pub known: BTreeSet<String>,
    pub present: BTreeSet<String>,
}

/// Judge a run of the suite on `commit`.
pub fn judge(format: SuiteFormat, commit: &str, ran: &Ran, expect: &Expect) -> (SuiteRun, Tests) {
    let tests = parse(format, &ran.output);
    // A night begun by an earlier version knows its tests by their shorter names.
    let known: BTreeSet<String> = tests.failed.iter().filter(|t| expect.known.contains(*t) || expect.known.contains(&short(t))).cloned().collect();
    let new: Vec<String> = tests.failed.difference(&known).cloned().collect();
    let gone: Vec<&String> = expect
        .present
        .iter()
        .filter(|t| !tests.passed.contains(*t) && !tests.failed.contains(*t))
        .collect();
    let whole = match format {
        SuiteFormat::Exit => ran.code == Some(0),
        SuiteFormat::Cargo => complete(&ran.output, ran.code, &known),
    };
    let green = whole && new.is_empty() && gone.is_empty();
    let mut tail = String::new();
    if !green {
        if !gone.is_empty() && new.is_empty() {
            let names: Vec<&str> = gone.iter().take(20).map(|s| s.as_str()).collect();
            tail = format!("{} tests that ran before did not run: {}\n", gone.len(), names.join(", "));
        }
        if format == SuiteFormat::Cargo && !complete(&ran.output, ran.code, &tests.failed) {
            tail.push_str("the run does not account for all of its tests: a test binary crashed or left before its end, or something other than a named test failed\n");
        }
        if ran.timed_out {
            tail.push_str(&format!("stopped at its time limit after {} s\n", ran.seconds));
        }
        tail.push_str(&telling(&ran.output));
    }
    let run = SuiteRun {
        commit: commit.to_owned(),
        green,
        passed: tests.passed.len(),
        failed: new,
        known: known.into_iter().collect(),
        flaky: Vec::new(),
        seconds: ran.seconds,
        tail,
    };
    (run, tests)
}

/// The part of a failed run's output that says why: compiler errors and panics first, then its
/// end.
pub fn telling(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let mut kept = Vec::new();
    let mut i = 0;
    while i < lines.len() && kept.len() < 60 {
        let l = lines[i];
        if l.starts_with("error") || l.contains("panicked at") || l.contains("assertion") {
            kept.extend(lines[i..].iter().take(8).copied());
            i += 8;
        } else {
            i += 1;
        }
    }
    let head: String = kept.join("\n").chars().take(TAIL).collect();
    let skip = output.chars().count().saturating_sub(TAIL / 2);
    let end: String = output.chars().skip(skip).collect();
    if head.is_empty() { end } else { format!("{head}\n[...]\n{end}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: &str = "\
     Running unittests src/lib.rs (target/debug/deps/a_lib-01ab)
test x::one ... ok
test x::two ... FAILED
     Running tests/t.rs (target/debug/build/a-crate/99/out/t-77)
test one ... noise from the test
ok
test two ... ignored, slow
test three - should panic ... ok
";

    fn ran(code: i32, output: &str) -> Ran {
        Ran { code: Some(code), output: output.into(), ..Ran::default() }
    }

    #[test]
    fn tests_are_named_by_binary_so_equal_names_stay_apart() {
        let t = parse(SuiteFormat::Cargo, OUT);
        assert_eq!(t.passed.iter().map(String::as_str).collect::<Vec<_>>(), ["a-crate/t:tests/t.rs one", "a-crate/t:tests/t.rs three", "a_lib:src/lib.rs x::one"]);
        assert_eq!(t.failed.iter().map(String::as_str).collect::<Vec<_>>(), ["a_lib:src/lib.rs x::two"]);
    }

    // spec: night-shift.AC-018
    #[test]
    fn a_failure_known_from_the_start_does_not_block_and_a_new_one_does() {
        let known = Expect { known: ["a_lib:src/lib.rs x::two".to_owned()].into(), ..Expect::default() };
        assert!(judge(SuiteFormat::Cargo, "c", &ran(101, OUT), &known).0.green);
        // As a journal of before has it.
        let old = Expect { known: ["a_lib x::two".to_owned()].into(), ..Expect::default() };
        assert!(judge(SuiteFormat::Cargo, "c", &ran(101, OUT), &old).0.green);
        assert_eq!(short("a-crate/t:tests/t.rs#2 one"), "t one");
        assert!(!judge(SuiteFormat::Cargo, "c", &ran(101, OUT), &Expect::default()).0.green);
        // A build that breaks names no failing test: still not green.
        assert!(!judge(SuiteFormat::Cargo, "c", &ran(101, "error: could not compile"), &known).0.green);
    }

    /// What cargo prints of one test binary.
    fn binary(source: &str, file: &str, lines: &[&str], passed: usize, failed: usize) -> String {
        format!(
            "     Running {source} (target/debug/deps/{file}-0a1b)\n\nrunning {} tests\n{}\n\ntest result: x. {passed} passed; {failed} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n",
            passed + failed,
            lines.join("\n")
        )
    }

    // spec: night-shift.R-013
    #[test]
    fn a_failure_in_one_crate_is_not_hidden_by_its_namesake_in_another() {
        let out = binary("tests/t.rs", "t", &["test one ... FAILED"], 0, 1) + &binary("tests/t.rs", "t", &["test one ... ok"], 1, 0);
        let t = parse(SuiteFormat::Cargo, &out);
        assert!(t.failed.is_disjoint(&t.passed), "{t:?}");
        assert_eq!((t.failed.len(), t.passed.len()), (1, 1), "{t:?}");
        assert_eq!(bare(t.passed.iter().next().expect("one")), "one");
    }

    // spec: night-shift.R-013
    #[test]
    fn a_run_that_does_not_account_for_its_tests_is_not_green() {
        let expect = Expect { known: ["a_lib:src/lib.rs old".to_owned()].into(), ..Expect::default() };
        let judged = |code, out: &str| judge(SuiteFormat::Cargo, "c", &ran(code, out), &expect).0;
        let good = binary("unittests src/lib.rs", "b", &["test x ... ok"], 1, 0);
        let old = binary("unittests src/lib.rs", "a_lib", &["test old ... noise", "FAILED", "test y ... ok"], 1, 1) + "error: test failed, to rerun pass `-p a --lib`\n";
        assert!(judged(0, &good).green);
        assert!(judged(101, &format!("{old}{good}")).green, "a failure known before");
        // A new test aborts: it is never said to have failed.
        let crashed = "     Running tests/new.rs (target/debug/deps/new-1)\n\nrunning 2 tests\ntest a ... ok\nerror: test failed, to rerun pass `-p a --test new`\n";
        let run = judged(101, &format!("{old}{crashed}"));
        assert!(!run.green && run.tail.contains("does not account"), "{}", run.tail);
        assert!(!judged(0, crashed).green, "it left early with a good status");
        // One without cargo's harness fails beside the known one.
        assert!(!judged(101, &format!("{old}     Running tests/own.rs (target/debug/deps/own-1)\nerror: test failed, to rerun pass `-p a --test own`\n")).green);
        // More tests said to pass than the binary counts.
        assert!(!judged(0, &binary("tests/t.rs", "t", &["test one ... ok", "test two ... ok"], 1, 0)).green);
        assert!(!judged(101, &good).green, "nothing says why it failed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_a_run_said_cannot_be_taken_back_nor_written_elsewhere() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tree, build, precious) = (dir.path().join("tree"), dir.path().join("b"), dir.path().join("precious"));
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::write(&precious, "mine").expect("precious");
        let run = |c: &str| {
            Runner::Open.run(c, &tree, &build, &Settings::default(), Duration::from_secs(20), &Stop::default()).expect("run")
        };
        run("ln -sf ../precious ../b/run.log");
        let said = run("echo first; : > /proc/self/fd/1; truncate -s 0 /proc/self/fd/1; rm -f ../b/run.log; echo last; exit 3");
        assert_eq!(std::fs::read_to_string(&precious).expect("read"), "mine");
        assert!(said.output.starts_with("first") && said.output.ends_with("last\n"), "{}", said.output);
        assert_eq!(said.code, Some(3));
    }

    #[test]
    fn a_test_that_no_longer_runs_is_not_green() {
        let expect = Expect { known: ["a_lib:src/lib.rs x::two".to_owned()].into(), present: ["t gone".to_owned()].into() };
        let (run, _) = judge(SuiteFormat::Cargo, "c", &ran(101, OUT), &expect);
        assert!(!run.green);
        assert!(run.tail.contains("t gone"), "{}", run.tail);
    }
}
