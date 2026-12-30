//! Real windows (a PTY of the test's own), real holders and small shell programs: what a person
//! has when they type `claude` with FleetOS (specs/held-sessions.md).

use std::io::{BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

const EXE: &str = env!("CARGO_BIN_EXE_fleetos");

struct Home(tempfile::TempDir);

impl Home {
    /// Short: a socket's path may have about 100 bytes.
    fn new() -> Home {
        Home(tempfile::Builder::new().prefix("fh").tempdir_in("/tmp").expect("home"))
    }

    fn path(&self) -> PathBuf {
        self.0.path().canonicalize().expect("home")
    }

    fn fleetos(&self, args: &[&str]) -> String {
        let out = Command::new(EXE).args(args).env("FLEETOS_HOME", self.path()).output().expect("run");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn sessions(&self) -> Vec<serde_json::Value> {
        serde_json::from_str(&self.fleetos(&["held", "--json"])).expect("sessions")
    }

    /// Wait for the list to be as `wanted`.
    fn until(&self, wanted: impl Fn(&[serde_json::Value]) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let all = self.sessions();
            if wanted(&all) {
                return;
            }
            assert!(Instant::now() < end, "{all:?}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        for s in self.sessions() {
            self.fleetos(&["held", "end", s["name"].as_str().unwrap_or("")]);
        }
    }
}

type Seen = Arc<(Mutex<Vec<u8>>, Condvar)>;

/// A terminal window with a command in it.
struct Window {
    child: Box<dyn Child + Send + Sync>,
    master: Option<Box<dyn MasterPty + Send>>,
    keys: Box<dyn Write + Send>,
    seen: Seen,
}

fn size(rows: u16, cols: u16) -> PtySize {
    PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }
}

impl Window {
    fn open(home: &Home, cwd: &Path, args: &[&str], (rows, cols): (u16, u16)) -> Window {
        let mut all = vec![EXE];
        all.extend(args);
        Window::run(home, cwd, &all, (rows, cols), &[])
    }

    fn run(home: &Home, cwd: &Path, argv: &[&str], (rows, cols): (u16, u16), env: &[(&str, &str)]) -> Window {
        let pair = native_pty_system().openpty(size(rows, cols)).expect("pty");
        let mut cmd = CommandBuilder::from_argv(argv.iter().map(Into::into).collect());
        cmd.cwd(cwd);
        // Nothing of the environment the tests run in: it says that an agent started them, and
        // what these programs print, keys and tokens with it, ends up in a failure's message.
        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        cmd.env("SHELL", "/bin/bash");
        cmd.env("TERM", "xterm-256color");
        // macOS gives every program that has none this one.
        cmd.env("__CF_USER_TEXT_ENCODING", "0x1F5:0x0:0x0");
        cmd.env("FLEETOS_HOME", home.path());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = pair.slave.spawn_command(cmd).expect("window");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let keys = pair.master.take_writer().expect("writer");
        let seen: Seen = Arc::default();
        let to = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                to.0.lock().expect("seen").extend_from_slice(&buf[..n]);
                to.1.notify_all();
            }
        });
        Window { child, master: Some(pair.master), keys, seen }
    }

    fn type_(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).expect("type");
        self.keys.flush().expect("type");
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.0.lock().expect("seen")).into_owned()
    }

    fn clear(&self) {
        self.seen.0.lock().expect("seen").clear();
    }

    fn sees(&self, text: &str) {
        let end = Instant::now() + Duration::from_secs(10);
        let mut seen = self.seen.0.lock().expect("seen");
        while !String::from_utf8_lossy(&seen).contains(text) {
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no {text:?} in {:?}", String::from_utf8_lossy(&seen));
            seen = self.seen.1.wait_timeout(seen, left).expect("seen").0;
        }
    }

    fn code(&mut self) -> u32 {
        self.child.wait().expect("exit").exit_code()
    }

    fn resize(&self, rows: u16, cols: u16) {
        self.master.as_ref().expect("open").resize(size(rows, cols)).expect("resize");
    }

    /// As when a person closes it: the terminal goes away, and its programs get a hangup.
    fn close(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Only now: this writer types Enter and Ctrl-D when it is dropped.
        self.keys = Box::new(std::io::sink());
        self.master = None;
    }
}

fn script(home: &Home, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let file = home.path().join(name);
    std::fs::write(&file, format!("#!/bin/bash\n{body}\n")).expect("script");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("mode");
    file.to_string_lossy().into_owned()
}

fn alive(pid: u64) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).output().is_ok_and(|o| o.status.success())
}

// spec: held-sessions.AC-002
#[test]
fn a_held_program_has_what_its_window_has() {
    let home = Home::new();
    let folder = home.path().join("My App");
    std::fs::create_dir(&folder).expect("folder");
    // `_` is the shell's own: the program's path as this shell was started.
    let show = script(&home, "show", "printf '<%s>' \"$@\"; echo; env | grep -v '^_=' | sort; pwd; umask; stty size; echo end; exit 7");
    let args = [show.as_str(), "a b", "", "--flag=é", "-p", "--", "--help", "--serve"];
    let mut plain = Window::run(&home, &folder, &args, (30, 100), &[("ODD", "x\ny")]);
    let mut held = vec![EXE, "hold"];
    held.extend(args);
    let mut held = Window::run(&home, &folder, &held, (30, 100), &[("ODD", "x\ny")]);
    assert_eq!((plain.code(), held.code()), (7, 7));
    plain.sees("end\r\n");
    held.sees("end\r\n");
    assert_eq!(held.text(), plain.text());
    assert!(held.text().starts_with("<a b><><--flag=é><-p><--><--help><--serve>"), "{}", held.text());
    assert!(home.sessions().is_empty());
}

// spec: held-sessions.AC-003
#[test]
fn a_call_without_a_person_gets_the_program_itself() {
    let home = Home::new();
    let claude = script(&home, "claude", "echo ran \"$@\"; sleep 0.5");
    let cwd = home.path();
    for (env, args) in [
        (vec![], vec!["-p", "hi"]),
        (vec![], vec!["mcp", "list"]),
        (vec![("FLEETOS_WORKER", "w1")], vec![]),
        (vec![("CLAUDECODE", "1")], vec![]),
    ] {
        let mut argv = vec![EXE, "hold", &claude];
        argv.extend(&args);
        let mut w = Window::run(&home, &cwd, &argv, (24, 80), &env);
        w.sees("ran");
        assert!(home.sessions().is_empty(), "{args:?}");
        assert_eq!(w.code(), 0);
    }
    let out = Command::new(EXE).args(["hold", &claude, "x"]).env("FLEETOS_HOME", home.path()).output().expect("run");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran x\n");
    assert!(!home.path().join("held").exists());
}

// spec: held-sessions.AC-004
#[test]
fn a_stuck_holder_does_not_keep_the_person_waiting() {
    let home = Home::new();
    let cwd = home.path();
    // Learn this build's socket name from a real holder, then take its place and say nothing.
    let mut w = Window::open(&home, &cwd, &["hold", "true"], (24, 80));
    assert_eq!(w.code(), 0);
    let held = home.path().join("held");
    let lock = std::fs::read_dir(&held)
        .expect("held")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "lock"))
        .expect("lock");
    let end = Instant::now() + Duration::from_secs(5);
    while lock.with_extension("sock").exists() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(10));
    }
    let _stuck = std::os::unix::net::UnixListener::bind(lock.with_extension("sock")).expect("bind");
    let began = Instant::now();
    let mut w = Window::open(&home, &cwd, &["hold", "echo", "started"], (24, 80));
    w.sees("started");
    assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
    assert!(w.text().contains("cannot be joined"), "{}", w.text());
    assert_eq!(w.code(), 0);
}

// spec: held-sessions.AC-005
#[test]
fn every_byte_and_every_key_goes_through_as_it_is() {
    let home = Home::new();
    let all = "stty raw -echo; for i in {0..255}; do printf \"\\\\x$(printf %02x $i)\"; done; printf ready; \
               head -c 256 | od -An -v -tx1 | tr -d ' \\n'; printf done";
    let p = script(&home, "bytes", all);
    let mut w = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    w.sees("ready");
    let every: Vec<u8> = (0..=255).collect();
    assert_eq!(&w.seen.0.lock().expect("seen")[..256], &every[..]);
    w.keys.write_all(&every).expect("keys");
    w.keys.flush().expect("keys");
    w.sees("done");
    let hex: String = every.iter().map(|b| format!("{b:02x}")).collect();
    assert!(w.text().contains(&format!("ready{hex}done")), "{}", w.text());
}

// spec: held-sessions.AC-006
#[test]
fn a_program_that_stops_itself_gives_the_shell_back() {
    let home = Home::new();
    let p = script(&home, "stops", "echo one; kill -TSTP $$; echo two; read x; echo got $x");
    let mut w = Window::run(&home, &home.path(), &["bash", "--norc", "-i"], (24, 80), &[("PS1", "$ ")]);
    w.type_(&format!("{EXE} hold {p}\r"));
    w.sees("one");
    w.sees("Stopped");
    w.clear();
    w.type_("echo back-$((40+2))\r");
    w.sees("back-42");
    assert!(!w.text().contains("two"));
    w.type_("fg\r");
    w.sees("two");
    w.type_("hi\r");
    w.sees("got hi");

    // With no window nobody could type `fg`.
    let q = script(&home, "later", "read x; kill -STOP $$; echo went-on > went-on; read y");
    let w2 = Window::open(&home, &home.path(), &["hold", &q], (24, 80));
    home.until(|all| all.len() == 1);
    let name = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    w2.close();
    home.until(|all| all[0]["window"] == false);
    let mut a = Window::open(&home, &home.path(), &["attach", &name], (24, 80));
    a.sees("detach");
    a.type_("x\r");
    let end = Instant::now() + Duration::from_secs(10);
    while !home.path().join("went-on").exists() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(20));
    }
}

// spec: held-sessions.AC-007
#[test]
fn a_closed_window_leaves_the_program_running() {
    let home = Home::new();
    let p = script(&home, "talk", "echo hello; while read x; do echo \"you said $x\"; done");
    let w = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    w.sees("hello");
    let pid = home.sessions()[0]["pid"].as_u64().expect("pid");
    w.close();
    home.until(|all| all.len() == 1 && all[0]["window"] == false);
    assert!(alive(pid));

    let name = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    let mut a = Window::open(&home, &home.path(), &["attach", &name], (24, 80));
    a.sees("hello");
    a.type_("again\r");
    a.sees("you said again");
    a.type_("\x1d");
    a.sees("keeps running");
    assert_eq!(a.code(), 0);
    assert!(alive(pid));
    home.fleetos(&["held", "end", &name]);
    home.until(|all| all.is_empty());
    assert!(!alive(pid));
}

// spec: held-sessions.AC-009
// spec: held-sessions.AC-010
#[test]
fn the_screen_used_last_has_its_size() {
    let home = Home::new();
    let p = script(
        &home,
        "sized",
        r#"exec perl -e '$| = 1; system("stty -echo"); $SIG{WINCH} = sub { system("stty size") }; system("stty size");
           while (1) { my $n = sysread(STDIN, my $x, 99); next unless defined $n; last unless $n; chomp $x; print "key:$x:\n" }'"#,
    );
    let mut w = Window::open(&home, &home.path(), &["hold", &p], (30, 120));
    w.sees("30 120");
    let name = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    let mut a = Window::open(&home, &home.path(), &["attach", &name], (21, 40));
    a.sees("30 120");
    // Watching takes nothing, and neither does what a terminal says by itself.
    a.type_("\x1b[I\x1b[?62;4c");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!w.text().contains("In use"), "{}", w.text());
    a.type_("small\r");
    w.sees("In use in another terminal");
    a.sees("20 40");
    a.sees("key:small:");
    w.clear();
    w.type_("\x1b[O\x1b]11;rgb:0/0/0\x07");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(w.text(), "");
    w.type_("Z");
    w.sees("30 120");
    w.type_("mine\r");
    w.sees("key:mine:");
    assert!(!w.text().contains('Z'), "{}", w.text());
    w.resize(33, 90);
    w.sees("33 90");
    // It leaves the other viewer watching, and a viewer that leaves changes nothing here.
    a.type_("\x1d");
    a.sees("keeps running");
    w.type_("still\r");
    w.sees("key:still:");
}

// spec: held-sessions.AC-012
#[test]
fn an_agents_process_is_refused() {
    let home = Home::new();
    let p = script(
        &home,
        "inside",
        &format!("env -u CLAUDECODE {EXE} held --json; echo; {EXE} attach fh; {EXE} hold echo plain; echo over; read x"),
    );
    let w = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    w.sees("over");
    let text = w.text();
    assert!(text.contains("only a person can use"), "{text}");
    assert!(text.contains("plain"), "{text}");
    assert!(!text.contains("cannot be joined"), "{text}");
    assert_eq!(home.sessions().len(), 1);
    for f in std::fs::read_dir(home.path().join("held")).expect("held").flatten() {
        use std::os::unix::fs::PermissionsExt;
        if f.path().extension().is_some_and(|e| e == "sock") {
            assert_eq!(f.metadata().expect("mode").permissions().mode() & 0o777, 0o600);
        }
    }
}

// spec: held-sessions.AC-014
#[test]
fn a_holder_of_an_older_build_keeps_its_sessions() {
    let home = Home::new();
    let old = home.path().join("fleetos-old");
    std::fs::copy(EXE, &old).expect("copy");
    let p = script(&home, "ask", "echo hello; read x; echo bye $x");
    let old = old.to_string_lossy().into_owned();
    let mut first = Window::run(&home, &home.path(), &[&old, "hold", &p], (24, 80), &[]);
    first.sees("hello");
    let mut second = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    second.sees("hello");
    let sockets = || {
        std::fs::read_dir(home.path().join("held"))
            .expect("held")
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|e| e == "sock"))
            .count()
    };
    assert_eq!(sockets(), 2);
    let names: Vec<_> = home.sessions().iter().map(|s| s["name"].clone()).collect();
    assert_eq!(names.len(), 2);
    assert_ne!(names[0], names[1]);
    first.type_("one\r");
    assert_eq!(first.code(), 0);
    let end = Instant::now() + Duration::from_secs(5);
    while sockets() != 1 {
        assert!(Instant::now() < end, "the old holder is still there");
        std::thread::sleep(Duration::from_millis(20));
    }
    second.type_("two\r");
    second.sees("bye two");
}

// spec: held-sessions.AC-016
#[test]
fn a_viewer_that_does_not_read_does_not_stop_the_others() {
    use fleetos_holder::{client::Client, proto};
    let home = Home::new();
    let p = script(&home, "flood", "read x; head -c 30000000 /dev/zero | tr '\\0' 'a'; echo; echo the-end; read y");
    let mut w = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    home.until(|all| all.len() == 1);
    let name = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    let socket = std::fs::read_dir(home.path().join("held"))
        .expect("held")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "sock"))
        .expect("socket");
    let mut deaf = Client::connect(&socket).expect("connect");
    let join = proto::Join { name, place: "a test".into(), rows: 24, cols: 80 };
    deaf.send(proto::JOIN, &join.encode()).expect("join");
    home.until(|all| all[0]["viewers"] == 1);
    w.type_("go\r");
    let end = Instant::now() + Duration::from_secs(25);
    while !w.text().contains("the-end") {
        assert!(Instant::now() < end, "{} bytes", w.text().len());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(w.text().matches('a').count(), 30_000_000);
    home.until(|all| all[0]["viewers"] == 0);
}

/// fleetosd over a home, with no agent of its own. It is killed as in a crash.
struct Daemon(std::process::Child);

impl Daemon {
    fn start(home: &Home) -> Daemon {
        let mut c = Command::new(EXE);
        c.arg("daemon").env("FLEETOS_HOME", home.path()).stdout(std::process::Stdio::null());
        c.env_remove("FLEETOS_ENDPOINT").env_remove("FLEETOS_WORKER").stderr(std::process::Stdio::null());
        let d = Daemon(c.spawn().expect("daemon"));
        let end = Instant::now() + Duration::from_secs(20);
        while call(home, "ping", serde_json::json!(null)).is_none() {
            assert!(Instant::now() < end, "fleetosd does not answer");
            std::thread::sleep(Duration::from_millis(30));
        }
        d
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Ask fleetosd: its answer, and the connection.
fn ask(home: &Home, method: &str, params: serde_json::Value) -> Option<(serde_json::Value, std::io::BufReader<UnixStream>)> {
    let mut s = UnixStream::connect(home.path().join("fleetosd.sock")).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    writeln!(s, "{}", serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })).ok()?;
    let mut s = std::io::BufReader::new(s);
    let mut line = String::new();
    s.read_line(&mut line).ok()?;
    Some((serde_json::from_str(&line).ok()?, s))
}

fn call(home: &Home, method: &str, params: serde_json::Value) -> Option<serde_json::Value> {
    ask(home, method, params)?.0.get("result").cloned()
}

fn card(home: &Home, name: &str) -> serde_json::Value {
    let all = call(home, "held", serde_json::json!({ "as": "human" })).expect("held");
    all.as_array().expect("list").iter().find(|s| s["name"] == *name).cloned().unwrap_or_default()
}

/// Wait up to `within` for the card of `name` to be as `wanted`.
fn card_is(home: &Home, name: &str, within: u64, wanted: impl Fn(&serde_json::Value) -> bool) {
    let end = Instant::now() + Duration::from_millis(within);
    loop {
        let c = card(home, name);
        if wanted(&c) {
            return;
        }
        assert!(Instant::now() < end, "{c}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Join `name` through fleetosd, as the page does, and read until its screen has `text`.
fn join(home: &Home, name: &str, text: &str) -> UnixStream {
    let p = serde_json::json!({ "worker": name, "rows": 24, "cols": 80, "from": "page" });
    let (said, mut s) = ask(home, "attach", p).expect("an answer");
    assert!(said.get("result").is_some(), "{said}");
    let mut seen = String::new();
    while !seen.contains(text) {
        let mut head = [0u8; 5];
        s.read_exact(&mut head).unwrap_or_else(|e| panic!("{e}, no {text:?} in {seen:?}"));
        let mut data = vec![0u8; u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize];
        s.read_exact(&mut data).expect("frame");
        if head[0] == 0 {
            seen.push_str(&String::from_utf8_lossy(&data));
        }
    }
    s.into_inner()
}

// spec: own-agents.AC-009
#[test]
fn a_program_that_never_heard_of_fleetos_is_writing_or_quiet() {
    let home = Home::new();
    let _d = Daemon::start(&home);
    let p = script(&home, "tool", "echo ready; read x; for i in $(seq 20); do echo $i; sleep .1; done; echo over; read y");
    // Its holder starts after fleetosd, which hears of it by itself.
    let mut w = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    w.sees("ready");
    let name = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    card_is(&home, &name, 5000, |c| c["program"] == "tool" && c["writing"] == false);
    w.type_("\r");
    w.sees("2");
    card_is(&home, &name, 1000, |c| c["writing"] == true);
    w.sees("over");
    card_is(&home, &name, 1000, |c| c["writing"] == false);
    assert_eq!(card(&home, &name)["says"], serde_json::Value::Null);
}

// spec: own-agents.AC-010
#[test]
fn a_report_is_of_the_session_it_comes_from() {
    let home = Home::new();
    let _d = Daemon::start(&home);
    let p = script(&home, "tool", &format!("echo ready; read x; {EXE} report waiting --title Bills --message 'May I?'; echo told; read y; echo $y; read z"));
    let mut a = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    a.sees("ready");
    let first = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    let b = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    b.sees("ready");
    let all = home.sessions();
    let second = all.iter().filter_map(|s| s["name"].as_str()).find(|n| *n != first).expect("another").to_owned();
    a.type_("\r");
    a.sees("told");
    card_is(&home, &first, 1000, |c| c["says"]["state"] == "waiting" && c["says"]["message"] == "May I?");
    assert_eq!(card(&home, &first)["says"]["answered"], false);
    assert_eq!(card(&home, &second)["says"], serde_json::Value::Null);
    a.type_("yes\r");
    card_is(&home, &first, 1000, |c| c["says"]["answered"] == true && c["says"]["title"] == "Bills");
}

// spec: own-agents.AC-011
#[test]
fn a_report_outside_a_held_session_says_nothing() {
    let home = Home::new();
    let args = ["report", "done", "--message", "x"];
    let out = Command::new(EXE).args(args).env("FLEETOS_HOME", home.path()).output().expect("run");
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
}

// spec: held-sessions.AC-013
#[test]
fn a_session_does_not_notice_that_fleetosd_was_killed() {
    let home = Home::new();
    let d = Daemon::start(&home);
    let p = script(&home, "count", "for i in $(seq 1000 1200); do echo n$i; sleep .03; done; read x; echo got $x; read y");
    let mut w = Window::open(&home, &home.path(), &["hold", &p], (24, 80));
    w.sees("n1005");
    let name = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    let mut before = join(&home, &name, "n1010");
    drop(d);
    let mut rest = Vec::new();
    let _ = before.read_to_end(&mut rest);
    let _d = Daemon::start(&home);
    card_is(&home, &name, 3000, |c| c["name"] == *name);
    let mut again = join(&home, &name, "n1200");
    // Any key takes the window back, so the page types last.
    again.write_all(&[0, 0, 4, b'y', b'e', b's', b'\r']).expect("type");
    card_is(&home, &name, 3000, |c| c["name"] == *name);
    join(&home, &name, "got yes");
    let seen = w.text();
    let missed: Vec<String> = (1000..=1200).map(|i| format!("n{i}")).filter(|n| !seen.contains(n)).collect();
    assert!(missed.is_empty(), "{missed:?}");
    w.type_("\r");
}

// spec: held-sessions.AC-012
#[test]
fn fleetosd_lets_no_held_program_join_a_session() {
    let home = Home::new();
    let _d = Daemon::start(&home);
    let ask = r#"{"jsonrpc":"2.0","id":1,"method":"attach","params":{"worker":"NAME","rows":24,"cols":80}}"#;
    let sock = home.path().join("fleetosd.sock");
    let other = script(&home, "plain", "echo ready; read x");
    let a = Window::open(&home, &home.path(), &["hold", &other], (24, 80));
    a.sees("ready");
    let name = home.sessions()[0]["name"].as_str().expect("name").to_owned();
    card_is(&home, &name, 5000, |c| c["name"] == *name);
    let p = script(&home, "inside", &format!("read x; echo '{}' | nc -U {} | head -c 300; echo over; read y", ask.replace("NAME", &name), sock.display()));
    let mut b = Window::open(&home, &home.path(), &["hold", &p], (24, 200));
    let end = Instant::now() + Duration::from_secs(5);
    while call(&home, "held", serde_json::json!({ "as": "human" })).is_none_or(|l| l.as_array().is_none_or(|l| l.len() < 2)) {
        assert!(Instant::now() < end, "fleetosd did not hear of the second session");
        std::thread::sleep(Duration::from_millis(20));
    }
    b.type_("\r");
    b.sees("only the person joins");
}
