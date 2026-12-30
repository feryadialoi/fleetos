//! The limits of specs/held-sessions.md R-017 to R-020, next to the same program in a plain PTY.
//! They say something only about a release build, alone on the machine:
//! `cargo test --release -p fleetos --test held_speed -- --ignored --test-threads 1 --nocapture`

use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

const EXE: &str = env!("CARGO_BIN_EXE_fleetos");

struct Run {
    child: Box<dyn Child + Send + Sync>,
    out: Box<dyn Read + Send>,
    keys: Box<dyn Write + Send>,
    _master: Box<dyn MasterPty + Send>,
}

fn run(home: &Path, held: bool, argv: &[&str]) -> Run {
    let pair = native_pty_system()
        .openpty(PtySize { rows: 40, cols: 120, pixel_width: 0, pixel_height: 0 })
        .expect("pty");
    let all: Vec<_> = [EXE, "hold"].iter().filter(|_| held).chain(argv).map(Into::into).collect();
    let mut cmd = CommandBuilder::from_argv(all);
    cmd.cwd(home);
    cmd.env_clear();
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    cmd.env("FLEETOS_HOME", home);
    let child = pair.slave.spawn_command(cmd).expect("run");
    Run {
        child,
        out: pair.master.try_clone_reader().expect("reader"),
        keys: pair.master.take_writer().expect("writer"),
        _master: pair.master,
    }
}

impl Run {
    fn until(&mut self, text: &str) {
        let (mut seen, mut buf) = (Vec::new(), [0u8; 4096]);
        while !String::from_utf8_lossy(&seen).contains(text) {
            let n = self.out.read(&mut buf).expect("output");
            assert!(n > 0);
            seen.extend_from_slice(&buf[..n]);
        }
    }
}

struct Home(tempfile::TempDir);

fn home() -> Home {
    Home(tempfile::Builder::new().prefix("fs").tempdir_in("/tmp").expect("home"))
}

impl Home {
    fn path(&self) -> &Path {
        self.0.path()
    }

    fn sessions(&self) -> serde_json::Value {
        let out = Command::new(EXE).args(["held", "--json"]).env("FLEETOS_HOME", self.path()).output();
        serde_json::from_slice(&out.expect("list").stdout).unwrap_or_default()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        for s in self.sessions().as_array().into_iter().flatten() {
            let name = s["name"].as_str().unwrap_or("");
            let _ = Command::new(EXE).args(["held", "end", name]).env("FLEETOS_HOME", self.path()).output();
        }
    }
}

const ECHO: &str =
    "system('stty raw -echo'); $| = 1; print 'ready'; while (sysread(STDIN, my $x, 99)) { syswrite(STDOUT, $x) }";

// spec: held-sessions.AC-017
#[test]
#[ignore = "a measurement, for a release build"]
fn a_key_takes_no_longer() {
    let home = home();
    let mut p99 = [Duration::ZERO; 2];
    for held in [false, true] {
        let mut w = run(home.path(), held, &["perl", "-e", ECHO]);
        w.until("ready");
        let mut all: Vec<Duration> = (0..10_000)
            .map(|_| {
                let began = Instant::now();
                w.keys.write_all(b"k").expect("key");
                w.out.read_exact(&mut [0u8]).expect("echo");
                began.elapsed()
            })
            .collect();
        all.sort();
        println!("held {held}: median {:?}, 99 of 100 {:?}, longest {:?}", all[5000], all[9900], all[9999]);
        p99[usize::from(held)] = all[9900];
        let _ = w.child.kill();
    }
    assert!(p99[1] <= p99[0] + Duration::from_millis(1), "{p99:?}");
}

// spec: held-sessions.AC-018
#[test]
#[ignore = "a measurement, for a release build"]
fn much_output_takes_no_longer() {
    let home = home();
    let file = home.path().join("100mb");
    let line = format!("{}\n", "x".repeat(99));
    std::fs::write(&file, line.repeat(1_000_000)).expect("file");
    let file = file.to_string_lossy().into_owned();
    let once = |held: bool| {
        let mut w = run(home.path(), held, &["sh", "-c", "stty raw; echo ready; cat \"$0\"", &file]);
        w.until("ready");
        let (began, mut n, mut buf) = (Instant::now(), 0, vec![0u8; 65536]);
        while n < 100_000_000 {
            match w.out.read(&mut buf) {
                Ok(got @ 1..) => n += got,
                other => panic!("{other:?} after {n}"),
            }
        }
        began.elapsed()
    };
    let median = |held| {
        let mut all: Vec<Duration> = (0..5).map(|_| once(held)).collect();
        all.sort();
        all[2]
    };
    let (plain, held) = (median(false), median(true));
    println!("100 MB: plain {plain:?}, held {held:?}");
    assert!(held <= plain * 2, "{plain:?} {held:?}");
}

// spec: held-sessions.AC-019
#[test]
#[ignore = "a measurement, for a release build"]
fn starting_takes_little_longer() {
    let home = home();
    let time = |held: bool| {
        let began = Instant::now();
        let mut w = run(home.path(), held, &["echo", "started"]);
        w.until("started");
        let took = began.elapsed();
        w.child.wait().expect("exit");
        took
    };
    let median = |held: bool, pause: u64| {
        let mut all: Vec<Duration> = (0..20)
            .map(|_| {
                std::thread::sleep(Duration::from_millis(pause));
                time(held)
            })
            .collect();
        all.sort();
        all[10]
    };
    let plain = median(false, 0);
    // The holder ends with its last session, so each of these starts one.
    let cold = median(true, 200);
    let keeper = run(home.path(), true, &["cat"]);
    std::thread::sleep(Duration::from_millis(300));
    let warm = median(true, 0);
    println!("start: plain {plain:?}, with a holder {warm:?}, without one {cold:?}");
    drop(keeper);
    assert!(warm <= plain + Duration::from_millis(30), "{warm:?}");
    assert!(cold <= plain + Duration::from_millis(100), "{cold:?}");
}

// spec: held-sessions.AC-020
#[test]
#[ignore = "a measurement, for a release build"]
fn the_holder_is_small_and_sleeps() {
    let home = home();
    // Each has written more than is kept.
    let mut all: Vec<Run> = (0..20)
        .map(|_| run(home.path(), true, &["sh", "-c", "head -c 3000000 /dev/zero | tr '\\0' x; echo full; cat"]))
        .collect();
    for w in &mut all {
        w.until("full");
    }
    let list = home.sessions();
    let ps = |what: &str, pid: &str| {
        let out = Command::new("ps").args(["-o", what, "-p", pid]).output().expect("ps");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    // The program's parent is its runner, whose parent is the holder.
    let runner = ps("ppid=", &list[0]["pid"].to_string());
    let holder = ps("ppid=", &runner);
    let cpu = ps("time=", &holder);
    std::thread::sleep(Duration::from_secs(10));
    let after = ps("time=", &holder);
    let kb: u64 = ps("rss=", &holder).parse().expect("size");
    println!("20 sessions: {} MB and {} KB for each one's runner, processor time {cpu} and 10 s later {after}", kb / 1024, ps("rss=", &runner));
    assert_eq!(cpu, after);
    assert!(kb <= (10 + 30) * 1024, "{kb} KB");
}
