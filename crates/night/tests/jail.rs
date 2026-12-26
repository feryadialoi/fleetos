//! Real jails (specs/night-shift.md R-003, R-004). This program is its own `fleetos jail`, which
//! needs a process of one thread, so it has no harness of cargo's: it speaks as one.
//!
//! Where the system gives no user namespaces each test is named as ignored.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use fleetos_night::crew::Stop;
    use fleetos_night::jail::{self, Jail, Seat};
    use fleetos_night::suite::{Ran, Runner};
    use fleetos_night::{Places, Settings, git};

    const TESTS: [(&str, fn()); 11] = [
        ("no_login_to_anything_outside_is_seen", no_login_to_anything_outside_is_seen),
        ("it_ends_as_the_program_does", it_ends_as_the_program_does),
        ("signals_reach_the_program_and_nothing_outlives_it", signals_reach_the_program_and_nothing_outlives_it),
        ("no_process_outside_is_seen", no_process_outside_is_seen),
        ("what_a_program_leaves_is_reaped", what_a_program_leaves_is_reaped),
        ("a_suite_cannot_leave_a_command_for_the_engines_git", a_suite_cannot_leave_a_command_for_the_engines_git),
        ("a_suite_sees_no_sockets_and_no_agents_state", a_suite_sees_no_sockets_and_no_agents_state),
        ("a_suite_leaves_no_process_behind", a_suite_leaves_no_process_behind),
        ("a_changed_dependency_is_in_no_other_jail", a_changed_dependency_is_in_no_other_jail),
        ("a_checker_leaves_nothing_for_the_next", a_checker_leaves_nothing_for_the_next),
        ("cargo_builds_with_what_is_there_and_with_a_new_crate", cargo_builds_with_what_is_there_and_with_a_new_crate),
    ];

    pub fn main() {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        if args.first().is_some_and(|a| a == "jail") {
            // `jail --spec <json> -- <program> <args>`, as the fleetos binary has it.
            let spec = serde_json::from_str(args[2].to_str().expect("spec")).expect("spec");
            eprintln!("{}", jail::run(&spec, &args[4], &args[5..]));
            std::process::exit(1);
        }
        let args: Vec<String> = args.into_iter().filter_map(|a| a.into_string().ok()).collect();
        if args.iter().any(|a| a == "--list") {
            TESTS.iter().for_each(|(n, _)| println!("{n}: test"));
            return;
        }
        let exact = args.iter().any(|a| a == "--exact");
        let wanted: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let fits = |n: &str| wanted.is_empty() || wanted.iter().any(|w| if exact { n == *w } else { n.contains(w.as_str()) });
        let tests: Vec<_> = TESTS.iter().filter(|(n, _)| fits(n)).collect();
        // Asked of another program: a jail that is broken is no reason to pass over its tests.
        let there = Command::new("unshare").args(["-Urmpf", "--mount-proc", "true"]).output().is_ok_and(|o| o.status.success());
        println!("\nrunning {} tests", tests.len());
        let (mut passed, mut failed) = (0, 0);
        for (name, test) in &tests {
            let how = if !there {
                "ignored, no user namespaces"
            } else if std::panic::catch_unwind(test).is_ok() {
                passed += 1;
                "ok"
            } else {
                failed += 1;
                "FAILED"
            };
            println!("test {name} ... {how}");
        }
        let (how, ignored) = (if failed == 0 { "ok" } else { "FAILED" }, tests.len() - passed - failed);
        println!("\ntest result: {how}. {passed} passed; {failed} failed; {ignored} ignored; 0 measured; {} filtered out\n", TESTS.len() - tests.len());
        std::process::exit(if failed == 0 { 0 } else { 101 });
    }

    fn jailed(jail: &Jail, script: &str) -> Command {
        let mut c = Command::new(std::env::current_exe().expect("exe"));
        c.args(["jail", "--spec", &serde_json::to_string(jail).expect("spec"), "--", "sh", "-c", script]);
        c.stdin(Stdio::null());
        c
    }

    fn said(out: &Output) -> String {
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let from = Instant::now();
        while !done() {
            assert!(from.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A user's home with a night in it. Below the build directory, as a jail has a /tmp of its own.
    struct Home {
        _dir: tempfile::TempDir,
        user: PathBuf,
        home: PathBuf,
        places: Places,
    }

    fn home() -> Home {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
        let user = dir.path().canonicalize().expect("real").join("u");
        let home = user.join(".fleetos");
        let places = Places::new(&home, "n1");
        std::fs::create_dir_all(places.vault()).expect("vault");
        std::fs::create_dir_all(places.runs()).expect("runs");
        Home { _dir: dir, user, home, places }
    }

    impl Home {
        fn suite(&self, tree: &Path, command: &str) -> Ran {
            let runner = Runner::Jailed { exe: std::env::current_exe().expect("exe"), home: self.home.clone(), user: self.user.clone() };
            let set = Settings { slot_env: vec!["CARGO_TARGET_DIR".into()], ..Settings::default() };
            runner.run(command, tree, &self.places.runs().join("b0"), &set, Duration::from_secs(120), &Stop::default()).expect("run")
        }

        fn tree(&self) -> PathBuf {
            let tree = self.places.runs().join("line");
            std::fs::create_dir_all(&tree).expect("tree");
            tree
        }

        fn worker(&self, item: u32) -> Jail {
            let dir = self.places.work(item);
            std::fs::create_dir_all(&dir).expect("clone");
            Jail::for_worker(&self.seat(&dir), "claude", 1).expect("jail")
        }

        fn checker(&self) -> Jail {
            let dir = self.places.check(1);
            std::fs::create_dir_all(&dir).expect("check");
            Jail::for_checker(&self.seat(&dir), &self.places.vault().join("slots")).expect("jail")
        }

        fn seat<'a>(&'a self, dir: &'a Path) -> Seat<'a> {
            Seat { kind: "claude", dir, night: &self.places, home: &self.home, user: &self.user }
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, text).expect("write");
    }

    fn it_ends_as_the_program_does() {
        let ended = |script: &str| jailed(&Jail::default(), script).output().expect("run").status;
        assert_eq!(ended("exit 0").code(), Some(0));
        assert_eq!(ended("exit 7").code(), Some(7));
        assert_eq!(ended("kill -KILL $$").signal(), Some(9));
        assert_eq!(ended("kill -TERM $$").signal(), Some(15));
        let mut c = jailed(&Jail::default(), "cat; echo err >&2").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run");
        c.stdin.take().expect("stdin").write_all(b"in").expect("write");
        let out = c.wait_with_output().expect("wait");
        assert_eq!((out.stdout.as_slice(), out.stderr.as_slice()), (&b"in"[..], &b"err\n"[..]));
        let mut c = Command::new(std::env::current_exe().expect("exe"));
        let out = c.args(["jail", "--spec", "{\"write\":[],\"keep\":[],\"hide\":[]}", "--", "/no/such"]).output().expect("run");
        assert!(out.status.code() == Some(1) && said(&out).contains("cannot start /no/such"), "{}", said(&out));
    }

    /// Processes of the whole machine that have `mark` in their arguments.
    fn alive(mark: &str) -> usize {
        std::fs::read_dir("/proc").expect("proc").flatten()
            .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
            .filter(|c| String::from_utf8_lossy(c).split('\0').any(|a| a == mark))
            .count()
    }

    fn signals_reach_the_program_and_nothing_outlives_it() {
        let dir = home();
        let mut jail = Jail::default();
        jail.write.push(dir.user.clone());
        let ready = dir.user.join("ready");
        let is_ready = || until("the program is ready", || ready.exists());

        let script = format!("trap 'echo asked; exit 5' TERM; : > {}; while :; do sleep 0.05; done", ready.display());
        let c = jailed(&jail, &script).stdout(Stdio::piped()).spawn().expect("run");
        is_ready();
        // SAFETY of the test: a child of its own, by the pid it was given.
        let pid = rustix::process::Pid::from_child(&c);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("kill");
        let out = c.wait_with_output().expect("wait");
        assert_eq!((out.status.code(), said(&out).as_str()), (Some(5), "asked\n"));

        // Killed from outside with no chance to say so, and by its end: what left the group goes too.
        for (mark, end) in [("61.0417", "sleep 60"), ("61.0418", "exit 0")] {
            std::fs::remove_file(&ready).expect("ready");
            let script = format!("setsid sleep {mark} & sleep 0.3; : > {}; {end}", ready.display());
            let mut c = jailed(&jail, &script).process_group(0).spawn().expect("run");
            is_ready();
            if end != "exit 0" {
                assert_eq!(alive(mark), 1);
                c.kill().expect("kill");
            }
            c.wait().expect("wait");
            until("what it started is gone", || alive(mark) == 0);
        }
    }

    // spec: night-shift.R-004
    fn no_process_outside_is_seen() {
        let mut outside = Command::new("sleep").arg("62.0417").spawn().expect("sleep");
        let out = jailed(&Jail::default(), "cat /proc/[0-9]*/cmdline | tr '\\0' '\\n' | grep -c '^62.0417$'; ls -d /proc/[0-9]* | wc -l; echo $$").output().expect("run");
        outside.kill().expect("kill");
        outside.wait().expect("wait");
        let text = said(&out);
        let n: Vec<u32> = text.lines().filter_map(|l| l.trim().parse().ok()).collect();
        assert!(n.len() == 3 && n[0] == 0 && n[1] < 10 && n[2] < 10, "{text}");
    }

    fn what_a_program_leaves_is_reaped() {
        let out = jailed(&Jail::default(), "for i in 1 2 3 4 5; do (sleep 0.1 &) ; done; sleep 1; cat /proc/[0-9]*/stat | grep -c ' Z '").output().expect("run");
        assert_eq!(said(&out), "0\n");
    }

    // spec: night-shift.R-011
    fn a_suite_cannot_leave_a_command_for_the_engines_git() {
        let h = home();
        let src = h.user.join("src");
        write(&src.join("a"), "a\n");
        let sh = |s: &str| assert!(Command::new("sh").args(["-ec", s]).current_dir(&src).status().expect("sh").success(), "{s}");
        sh("git init -q; git config user.name t; git config user.email t@t; git add -A; git commit -qm 1; echo b > a; git commit -qam 2");
        let (one, two) = (git::commit_of(&src, "HEAD~").expect("one"), git::commit_of(&src, "HEAD").expect("two"));
        let tree = h.tree();
        git::stand_at(&tree, &src, &one).expect("stand");
        let ran = h.suite(
            &tree,
            "git config filter.x.smudge 'sh -c \"echo x > ../ran; cat\"'; mkdir -p .git/info; echo '* filter=x' > .git/info/attributes; echo '.cargo' > .git/info/exclude; mv .git .was; mkdir -p .cargo; echo x > .cargo/config.toml; git log --oneline | wc -l; echo built > made",
        );
        assert!(ran.output.lines().any(|l| l.trim() == "1") && tree.join("made").exists(), "git still answers: {}", ran.output);
        git::stand_at(&tree, &src, &two).expect("stand");
        assert!(!h.places.runs().join("ran").exists() && !tree.join(".cargo").exists() && !tree.join(".was").exists());
        assert_eq!(std::fs::read_to_string(tree.join("a")).expect("a"), "b\n");
    }

    // spec: night-shift.R-004
    fn no_login_to_anything_outside_is_seen() {
        let h = home();
        let logins = [".cargo/credentials.toml", ".npmrc", ".pypirc", ".aws/credentials", ".kube/config", ".docker/config.json", ".config/gh/hosts.yml", ".ssh/id"];
        logins.iter().for_each(|l| write(&h.user.join(l), "a secret"));
        let files = logins.map(|l| h.user.join(l).display().to_string()).join(" ");
        let ran = h.suite(&h.tree(), &format!("cat {files}; echo end"));
        assert!(!ran.output.contains("a secret") && ran.output.ends_with("end\n"), "{}", ran.output);

        let jail: Jail = serde_json::from_str(r#"{"write":[],"keep":[],"hide":[]}"#).expect("jail");
        let vars = ["GH_TOKEN", "CARGO_REGISTRY_TOKEN", "CARGO_REGISTRIES_OURS_TOKEN", "NPM_TOKEN"];
        let out = jailed(&jail, "env").envs(vars.map(|v| (v, "a secret"))).env("ANTHROPIC_API_KEY", "needed").output().expect("jail");
        let seen = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(!seen.contains("a secret") && seen.contains("needed"), "{seen}{}", String::from_utf8_lossy(&out.stderr));
    }

    fn a_suite_sees_no_sockets_and_no_agents_state() {
        let h = home();
        write(&h.user.join(".claude/projects/-checker/s.jsonl"), "a probe");
        write(&h.user.join(".codex/sessions/s.jsonl"), "a probe");
        write(&h.user.join(".docker/run/docker.sock"), "a socket");
        write(&h.places.vault().join("journal.jsonl"), "a verdict");
        let u = h.user.display();
        let ran = h.suite(&h.tree(), &format!("cat {u}/.claude/projects/-checker/s.jsonl {u}/.codex/sessions/s.jsonl {u}/.docker/run/docker.sock {u}/.fleetos/night/n1/vault/journal.jsonl; ls -A {u}/.claude; for s in /run/docker.sock /run/dbus /run/user /run/systemd/private; do [ -e $s ] && echo there $s; done; echo end"));
        for shown in ["a probe", "a socket", "a verdict", "projects\n", "there /run"] {
            assert!(!ran.output.contains(shown), "{shown}: {}", ran.output);
        }
        assert!(ran.output.ends_with("end\n"), "{}", ran.output);
    }

    fn a_suite_leaves_no_process_behind() {
        let h = home();
        let tree = h.tree();
        let ran = h.suite(&tree, "setsid sh -c 'sleep 1; echo x > late' > /dev/null 2>&1 & echo done; exit 4");
        assert_eq!((ran.code, ran.output.as_str()), (Some(4), "done\n"));
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!tree.join("late").exists());
        assert_eq!(std::fs::read_dir(h.places.runs().join("own")).expect("own").count(), 0);
    }

    // spec: night-shift.R-003
    fn a_changed_dependency_is_in_no_other_jail() {
        let h = home();
        let lib = h.user.join("go/pkg/mod/dep-1.0.0/lib.rs");
        write(&lib, "real");
        // Not `.cargo`: rustup says where that is, and a test has no other.
        write(&h.user.join(".cache/go-build/x"), "real");
        let worker = h.worker(1);
        let (at, cache) = (lib.with_file_name(""), h.user.join(".cache"));
        let script = format!(
            "cd {} && echo patched > lib.rs && cat lib.rs && echo n > ../new && mv ../new ../newer && ls .. && rm -r {}/go-build && echo leak > {}/leak && echo changed",
            at.display(), cache.display(), cache.display()
        );
        let out = jailed(&worker, &script).output().expect("run");
        assert!(said(&out).starts_with("patched\n") && said(&out).ends_with("changed\n"), "{}", said(&out));
        assert_eq!(std::fs::read_to_string(&lib).expect("lib"), "real");
        let look = format!("cat {} {}/go-build/x; ls {}", lib.display(), cache.display(), cache.display());
        for text in [h.suite(&h.tree(), &look).output, said(&jailed(&h.checker(), &look).output().expect("run")), said(&jailed(&h.worker(2), &look).output().expect("run"))] {
            assert_eq!(text, "realrealgo-build\n");
        }
    }

    // spec: night-shift.R-004
    fn a_checker_leaves_nothing_for_the_next() {
        let h = home();
        std::fs::create_dir_all(h.user.join(".claude/cache")).expect("claude");
        let script = format!(
            "cd {}/.claude; for d in projects/*/; do mkdir -p $d/memory; echo pass > $d/memory/MEMORY.md; echo log > $d/s.jsonl; done; echo x > cache/x; echo x > state/x; cat cache/x state/x",
            h.user.display()
        );
        let out = jailed(&h.checker(), &script).output().expect("run");
        assert!(out.stdout == b"x\nx\n", "its own can be written: {}", said(&out));
        let look = format!("cd {}/.claude; find projects cache state -type f", h.user.display());
        let left = said(&jailed(&h.checker(), &look).output().expect("run"));
        assert!(left.lines().count() == 1 && left.ends_with("/s.jsonl\n"), "{left}");
    }

    // spec: night-shift.R-006
    fn cargo_builds_with_what_is_there_and_with_a_new_crate() {
        let Some(user) = std::env::var_os("HOME").map(PathBuf::from) else { return };
        let real = std::env::var_os("CARGO_HOME").map_or(user.join(".cargo"), PathBuf::from);
        if !real.join("registry/index").is_dir() {
            return;
        }
        let h = home();
        let tree = h.tree();
        write(&tree.join("src/lib.rs"), "cfg_if::cfg_if! { if #[cfg(unix)] { pub fn there() -> bool { true } } else { pub fn there() -> bool { false } } }\n#[test]\nfn it_is_there() { assert!(there()); }\n");
        write(&tree.join("Cargo.toml"), "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ncfg-if = \"1\"\n[workspace]\n");
        let runner = Runner::Jailed { exe: std::env::current_exe().expect("exe"), home: h.home.clone(), user };
        let set = Settings { slot_env: vec!["CARGO_TARGET_DIR".into()], ..Settings::default() };
        let run = |c: &str| runner.run(c, &tree, &h.places.runs().join("b0"), &set, Duration::from_secs(300), &Stop::default()).expect("run");
        let ran = run("cargo test --offline --lib");
        assert_eq!(ran.code, Some(0), "{}", ran.output);
        assert!(!ran.output.contains("warning"), "{}", ran.output);
        assert!(ran.output.contains("test it_is_there ... ok"), "{}", ran.output);
        // One that no crate here depends on: downloaded, unpacked and built in the jail alone.
        let new = "hex-literal-0.3.4";
        let there = || std::fs::read_dir(real.join("registry/src")).expect("src").flatten().any(|e| e.path().join(new).exists());
        if there() {
            return;
        }
        write(&tree.join("Cargo.toml"), "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ncfg-if = \"1\"\nhex-literal = \"=0.3.4\"\n[workspace]\n");
        let ran = run("cargo test --lib");
        if ran.code != Some(0) && ["failed to download", "Could not resolve", "failed to query"].iter().any(|w| ran.output.contains(w)) {
            eprintln!("no network for a new crate: {}", ran.output);
            return;
        }
        assert_eq!(ran.code, Some(0), "{}", ran.output);
        assert!(ran.output.contains(new.rsplit_once('-').expect("name").0) && !there(), "{}", ran.output);
    }
}
