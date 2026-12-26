//! Runs a repository's tests, and reads what they said.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::crew::Stop;
use crate::jail::Jail;
use crate::{Result, Settings, SuiteFormat, SuiteRun};

/// Characters kept from the end of a failed run's output.
const TAIL: usize = 4000;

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
        let log = build.join("run.log");
        let out = File::create(&log)?;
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
        // Whatever it left running goes too.
        if let Some(pid) = i32::try_from(child.id()).ok().and_then(rustix::process::Pid::from_raw) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = child.wait();
        let output = String::from_utf8_lossy(&std::fs::read(&log)?).into_owned();
        Ok(Ran { code: status.and_then(|s| s.code()), output, seconds: started.elapsed().as_secs(), timed_out })
    }
}

/// The tests a run named, by `<binary> <test>` for cargo.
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
    // A test that prints while it runs has its result at the end of a later line.
    let mut open: Option<String> = None;
    for line in output.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Running ") {
            binary = binary_of(rest);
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

/// `unittests src/lib.rs (target/debug/deps/fleetos_daemon-0123)` as `fleetos_daemon`.
fn binary_of(rest: &str) -> String {
    let file = rest.rsplit_once('(').map_or(rest, |(_, p)| p).trim_end_matches(')');
    let name = file.rsplit('/').next().unwrap_or(file);
    name.rsplit_once('-').map_or(name, |(n, _)| n).to_owned()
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
    let new: Vec<String> = tests.failed.difference(&expect.known).cloned().collect();
    let gone: Vec<&String> = expect
        .present
        .iter()
        .filter(|t| !tests.passed.contains(*t) && !tests.failed.contains(*t))
        .collect();
    let only_known = !tests.failed.is_empty() && new.is_empty() && gone.is_empty() && ran.code.is_some_and(|c| c != 0);
    let green = (ran.code == Some(0) || only_known) && new.is_empty() && gone.is_empty();
    let mut tail = String::new();
    if !green {
        if !gone.is_empty() && new.is_empty() {
            let names: Vec<&str> = gone.iter().take(20).map(|s| s.as_str()).collect();
            tail = format!("{} tests that ran before did not run: {}\n", gone.len(), names.join(", "));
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
        known: tests.failed.intersection(&expect.known).cloned().collect(),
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
     Running tests/t.rs (target/debug/build/a/99/out/t-77)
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
        assert_eq!(t.passed.iter().map(String::as_str).collect::<Vec<_>>(), ["a_lib x::one", "t one", "t three"]);
        assert_eq!(t.failed.iter().map(String::as_str).collect::<Vec<_>>(), ["a_lib x::two"]);
    }

    // spec: night-shift.AC-018
    #[test]
    fn a_failure_known_from_the_start_does_not_block_and_a_new_one_does() {
        let known = Expect { known: ["a_lib x::two".to_owned()].into(), ..Expect::default() };
        assert!(judge(SuiteFormat::Cargo, "c", &ran(101, OUT), &known).0.green);
        assert!(!judge(SuiteFormat::Cargo, "c", &ran(101, OUT), &Expect::default()).0.green);
        // A build that breaks names no failing test: still not green.
        assert!(!judge(SuiteFormat::Cargo, "c", &ran(101, "error: could not compile"), &known).0.green);
    }

    #[test]
    fn a_test_that_no_longer_runs_is_not_green() {
        let expect = Expect { known: ["a_lib x::two".to_owned()].into(), present: ["t gone".to_owned()].into() };
        let (run, _) = judge(SuiteFormat::Cargo, "c", &ran(101, OUT), &expect);
        assert!(!run.green);
        assert!(run.tail.contains("t gone"), "{}", run.tail);
    }
}
