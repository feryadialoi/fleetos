//! Worktree per worker (DESIGN.md section 9.6): real daemon, real git, no mocks.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use fleetos_daemon::client::ClientError;
use fleetos_daemon::{Client, Paths};
use serde_json::json;

use common::DaemonGuard;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create repo dir");
    git(dir, &["init"]);
    git(dir, &["config", "user.name", "FleetOS Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    std::fs::write(dir.join("hello.txt"), "hello\n").expect("write hello.txt");
    git(dir, &["add", "hello.txt"]);
    git(dir, &["commit", "-m", "initial commit"]);
}

#[test]
fn spawn_worktree_refused_outside_git_repo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("create home");
    // cat refuses claude's flags and exits at once: a worker process that starts no agent. This
    // test needs only that its spawns succeed, not that a worker stays up.
    std::fs::write(
        home.join("config.toml"),
        "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"/bin/cat\"\n",
    )
    .expect("write config");
    let _guard = DaemonGuard::new(&home);

    let plain = dir.path().join("not-a-repo");
    std::fs::create_dir_all(&plain).expect("create plain dir");

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());

    let err = rt
        .block_on(client.call(
            "spawn",
            json!({
                "as": "human",
                "kind": "claude",
                "cwd": plain,
                "tier": "fast",
                "worktree": true,
            }),
        ))
        .expect_err("spawn outside git repo must fail");
    match err {
        ClientError::Rpc(rpc) => {
            assert_eq!(rpc.reason(), Some("worktree_failed"), "{rpc:?}");
            assert!(
                rpc.message.to_lowercase().contains("not a git repository"),
                "expected git stderr in error message, got: {}",
                rpc.message
            );
        }
        other => panic!("expected RpcError, got {other:?}"),
    }

    // Also verify the CLI `--worktree` flag forwards to the daemon and reports the error.
    let cli = Command::new(exe)
        .args(["spawn", "--kind", "claude", "--tier", "fast", "--worktree"])
        .arg("--cwd")
        .arg(&plain)
        .env("FLEETOS_HOME", &home)
        // It acts as the human, even when the tests run in a worker's shell.
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("run fleetos spawn");
    assert!(!cli.status.success(), "CLI spawn outside git repo must fail");
    let stderr = String::from_utf8_lossy(&cli.stderr);
    assert!(
        stderr.to_lowercase().contains("not a git repository"),
        "expected git stderr from CLI, got: {stderr}"
    );

    // A branch left over from an earlier worker of that name is not reused: the spawn takes
    // the next name, and the old branch stays as it was.
    let repo = dir.path().join("existing");
    init_git_repo(&repo);
    git(&repo, &["branch", "fleetos/claude.existing.w1"]);
    let old = git(&repo, &["rev-parse", "fleetos/claude.existing.w1"]);
    let worker = rt
        .block_on(client.call(
            "spawn",
            json!({
                "as": "human",
                "kind": "claude",
                "cwd": repo,
                "tier": "fast",
                "worktree": true,
            }),
        ))
        .expect("spawn skips the taken name");
    assert_eq!(worker["name"], json!("claude.existing.w2"), "{worker}");
    assert_eq!(worker["branch"], json!("fleetos/claude.existing.w2"), "{worker}");
    assert_eq!(git(&repo, &["rev-parse", "fleetos/claude.existing.w1"]), old);
    rt.block_on(client.call(
        "kill",
        json!({ "as": "human", "worker": "claude.existing.w2" }),
    ))
    .expect("kill");
}

#[test]
#[ignore = "starts a real fast Claude worker and spends tokens"]
fn spawn_worktree_creates_directory_and_branch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::write(home.join("config.toml"), "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n").expect("write config");
    let _guard = DaemonGuard::new(&home);

    let repo = dir.path().join("myrepo");
    init_git_repo(&repo);
    let top = PathBuf::from(git(&repo, &["rev-parse", "--show-toplevel"]));

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());

    let spawned = rt
        .block_on(client.call(
            "spawn",
            json!({
                "as": "human",
                "kind": "claude",
                "cwd": repo,
                "tier": "fast",
                "worktree": true,
            }),
        ))
        .expect("spawn worker in worktree");
    let name = spawned["name"].as_str().expect("worker name").to_owned();
    assert_eq!(name, "claude.myrepo.w1", "{spawned}");

    let expected_path = top.join(".fleetos").join("worktrees").join(&name);
    let expected_branch = format!("fleetos/{name}");
    assert_eq!(
        spawned["worktree"],
        json!(expected_path.display().to_string()),
        "{spawned}"
    );
    assert_eq!(
        spawned["cwd"],
        json!(expected_path.display().to_string()),
        "{spawned}"
    );
    assert_eq!(spawned["branch"], json!(expected_branch), "{spawned}");

    assert!(
        expected_path.is_dir(),
        "worktree directory missing: {}",
        expected_path.display()
    );
    assert!(
        expected_path.join("hello.txt").is_file(),
        "worktree did not check out repo files"
    );
    let rev = git(
        &repo,
        &["rev-parse", "--verify", &format!("refs/heads/{expected_branch}")],
    );
    assert!(!rev.is_empty(), "branch {expected_branch} missing");

    let status = rt
        .block_on(client.call("status", json!({ "worker": name })))
        .expect("worker status");
    assert_eq!(
        status[0]["worktree"],
        json!(expected_path.display().to_string()),
        "{status}"
    );
    assert_eq!(status[0]["branch"], json!(expected_branch), "{status}");

    // Verify the real Claude worker initializes and completes a turn inside the worktree.
    let dispatched = rt
        .block_on(client.call(
            "dispatch",
            json!({
                "as": "human",
                "worker": name,
                "prompt": "Reply with only OK.",
            }),
        ))
        .expect("dispatch turn");
    let task = dispatched["task"].clone();
    let mut watched = rt
        .block_on(client.call("watch", json!({ "task": task, "since": 0, "timeout_s": 50 })))
        .expect("watch turn");
    while !matches!(
        watched["task"]["state"].as_str(),
        Some("done" | "failed" | "cancelled")
    ) {
        watched = rt
            .block_on(client.call(
                "watch",
                json!({ "task": task, "since": watched["cursor"], "timeout_s": 50 }),
            ))
            .expect("watch turn completion");
    }
    assert_eq!(watched["task"]["state"], json!("done"), "{watched}");

    // Restarting the daemon resumes the worker in the same worktree directory.
    common::stop_daemon(&home);
    let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while rt.block_on(client.call("ping", json!(null))).is_ok() {
        assert!(
            std::time::Instant::now() < stop_deadline,
            "daemon did not stop after SIGTERM"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("restart daemon");
    let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let restored = loop {
        let s = rt
            .block_on(client.call("status", json!({ "worker": name })))
            .expect("restored status");
        if s[0]["state"] == json!("idle") {
            break s;
        }
        assert_ne!(
            s[0]["state"],
            json!("exited"),
            "restored worker exited: {s}"
        );
        assert!(
            std::time::Instant::now() < ready_deadline,
            "restored worker did not become idle: {s}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(restored[0]["name"], json!(name), "{restored}");
    assert_eq!(
        restored[0]["cwd"],
        json!(expected_path.display().to_string()),
        "{restored}"
    );
    assert_eq!(
        restored[0]["worktree"],
        json!(expected_path.display().to_string()),
        "{restored}"
    );
    assert_eq!(restored[0]["branch"], json!(expected_branch), "{restored}");

    // Killing the worker leaves the worktree and branch in place.
    rt.block_on(client.call("kill", json!({ "as": "human", "worker": name })))
        .expect("kill worker");
    assert!(
        expected_path.is_dir(),
        "kill must leave worktree directory in place"
    );
    let rev_after = git(
        &repo,
        &["rev-parse", "--verify", &format!("refs/heads/{expected_branch}")],
    );
    assert_eq!(rev, rev_after, "kill must leave branch in place");
}

/// A worktree can start from a remote's branch the repository has not fetched: the daemon
/// fetches it first. No agent runs; the worker is a script that waits on its input.
#[test]
fn spawn_worktree_starts_from_a_fetched_base() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("create home");
    let stay = dir.path().join("stay.sh");
    common::write_script(&stay, "#!/bin/sh\nwhile read -r line; do :; done\n");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            stay.display()
        ),
    )
    .expect("write config");
    let _guard = DaemonGuard::new(&home);

    // origin has main; the repo is a clone of it; then dev lands on origin from elsewhere.
    let seed = dir.path().join("seed");
    init_git_repo(&seed);
    let origin = dir.path().join("origin.git");
    git(dir.path(), &["clone", "--bare", "-q", seed.to_str().expect("utf8"), origin.to_str().expect("utf8")]);
    let repo = dir.path().join("repo");
    git(dir.path(), &["clone", "-q", origin.to_str().expect("utf8"), repo.to_str().expect("utf8")]);
    git(&seed, &["remote", "add", "origin", origin.to_str().expect("utf8")]);
    git(&seed, &["checkout", "-q", "-b", "dev"]);
    std::fs::write(seed.join("dev.txt"), "dev\n").expect("write dev.txt");
    git(&seed, &["add", "dev.txt"]);
    git(&seed, &["commit", "-q", "-m", "on dev"]);
    git(&seed, &["push", "-q", "origin", "dev"]);
    let dev = git(&seed, &["rev-parse", "HEAD"]);

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());
    let spawn = |extra: serde_json::Value| {
        let mut p = json!({ "as": "human", "kind": "claude", "cwd": repo, "tier": "fast" });
        for (k, v) in extra.as_object().expect("object") {
            p[k] = v.clone();
        }
        rt.block_on(client.call("spawn", p))
    };
    let refused = |extra: serde_json::Value, why: &str| match spawn(extra.clone()) {
        Err(ClientError::Rpc(rpc)) => assert!(rpc.message.contains(why), "{extra}: {}", rpc.message),
        other => panic!("{extra}: expected a refusal, got {other:?}"),
    };
    refused(json!({ "base": "origin/dev" }), "base goes with worktree");
    refused(json!({ "worktree": true, "base": "-q" }), "is not a branch");
    refused(json!({ "worktree": true, "base": "origin/nope" }), "cannot fetch origin/nope");
    refused(json!({ "worktree": true, "base": "nope" }), "is not a branch, tag or commit");

    let spawned = spawn(json!({ "worktree": true, "base": "origin/dev" })).expect("spawn");
    let cwd = PathBuf::from(spawned["cwd"].as_str().expect("cwd"));
    assert_eq!(git(&cwd, &["rev-parse", "HEAD"]), dev, "{spawned}");
    assert!(cwd.join("dev.txt").is_file());
    let name = spawned["name"].as_str().expect("name");
    let _ = rt.block_on(client.call("kill", json!({ "as": "human", "worker": name })));
}
