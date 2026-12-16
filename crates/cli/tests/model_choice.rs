//! A worker runs an exact model and effort, and `fleetos models` lists what each CLI offers
//! (specs/model-choice.md). A real daemon and shell scripts in the CLIs' place, no mocks.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::json;

use common::{DaemonGuard, stop_daemon, write_script};

/// Notes the arguments it got, then stays up.
const CLAUDE: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s\n' "$@" > "$here/args.new"
mv "$here/args.new" "$here/args"
while read -r line; do :; done
"#;

/// agy's list as `agy models` prints it.
const AGY: &str = "#!/bin/sh\n[ \"$1\" = models ] || exit 2\necho 'Fetching available models...'\n\
                   printf 'gemini-4-neon-high\\tGemini 4 Neon (High)\\n'\n\
                   printf 'claude-opus-5-5-high\\tClaude Opus 5.5 (High)\\n'\n";

/// A codex whose list fails.
const CODEX: &str = "#!/bin/sh\necho 'not logged in' >&2\nexit 3\n";

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.wait();
    }
}

/// A started daemon: fields drop in order, so it is stopped before it is waited for.
struct Running {
    _stop: DaemonGuard,
    _daemon: Reaped,
}

struct Fleet {
    dir: tempfile::TempDir,
    home: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
}

impl Fleet {
    fn new() -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        std::fs::create_dir_all(&home).expect("home");
        for (name, body) in [("claude.sh", CLAUDE), ("agy.sh", AGY), ("codex.sh", CODEX)] {
            write_script(&dir.path().join(name), body);
        }
        let p = |n: &str| dir.path().join(n).display().to_string();
        let config = format!(
            "[wake]\nenabled = false\n[workers]\nterminal = []\n\
             [programs]\nclaude = \"{}\"\nagy = \"{}\"\ncodex = \"{}\"\n",
            p("claude.sh"),
            p("agy.sh"),
            p("codex.sh")
        );
        std::fs::write(home.join("config.toml"), config).expect("config");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = Client::new(Paths::new(&home));
        Fleet { dir, home, rt, client }
    }

    fn start(&self) -> Running {
        let daemon = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("daemon")
            .env("FLEETOS_HOME", &self.home)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start daemon");
        let running = Running { _stop: DaemonGuard::new(&self.home), _daemon: Reaped(daemon) };
        wait_for("the daemon answering", || {
            self.rt.block_on(self.client.call("ping", json!(null))).is_ok()
        });
        running
    }

    fn cwd(&self) -> &Path {
        self.dir.path()
    }

    fn args(&self) -> String {
        let at = self.dir.path().join("args");
        wait_for("the worker starting", || at.exists());
        std::fs::read_to_string(at).expect("args")
    }
}

fn flag(args: &str, name: &str) -> Option<String> {
    let mut lines = args.lines();
    lines.position(|a| a == name)?;
    lines.next().map(str::to_owned)
}

// spec: model-choice.AC-003
// spec: model-choice.AC-005
#[test]
fn a_worker_runs_the_model_and_effort_it_was_given_across_a_restart() {
    let f = Fleet::new();
    let first = f.start();
    let spawn = json!({ "as": "human", "kind": "claude", "cwd": f.cwd(), "tier": "fast",
                        "model": "opus", "effort": "max" });
    f.rt.block_on(f.client.call("spawn", spawn)).expect("spawn");
    let args = f.args();
    assert_eq!(flag(&args, "--model").as_deref(), Some("opus"), "{args}");
    assert_eq!(flag(&args, "--effort").as_deref(), Some("max"), "over fast's low: {args}");

    std::fs::remove_file(f.dir.path().join("args")).expect("forget the first start");
    stop_daemon(&f.home);
    drop(first);
    let _second = f.start();
    let args = f.args();
    assert_eq!(flag(&args, "--model").as_deref(), Some("opus"), "{args}");
    assert_eq!(flag(&args, "--effort").as_deref(), Some("max"), "kept over a restart: {args}");
}

// spec: model-choice.AC-004
#[test]
fn opencode_refuses_an_effort() {
    let f = Fleet::new();
    let _daemon = f.start();
    let spawn = json!({ "as": "human", "kind": "opencode", "cwd": f.cwd(),
                        "model": "anthropic/claude-fable-5", "effort": "high" });
    let refused = f.rt.block_on(f.client.call("spawn", spawn)).expect_err("refused").to_string();
    assert!(refused.contains("provider/model#variant"), "{refused}");
}

// spec: model-choice.AC-002
#[test]
fn fleetos_models_prints_each_clis_list_or_says_which_command_failed() {
    let f = Fleet::new();
    let _daemon = f.start();
    let models = |kind: &str| {
        Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(["models", kind])
            .env("FLEETOS_HOME", &f.home)
            .output()
            .expect("fleetos models")
    };
    let out = models("agy");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("gemini-4-neon-high") && text.contains("Claude Opus 5.5 (High)"), "{text}");
    assert!(text.contains("standard gemini-4-carbon-medium"), "what each tier runs: {text}");

    let out = models("codex");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("codex.sh debug models") && err.contains("not logged in"), "{err}");
}
