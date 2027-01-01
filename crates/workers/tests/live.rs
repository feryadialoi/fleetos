//! Every worker driver against the real CLI on this machine. Opt-in, spends tokens:
//!
//!     cargo test -p fleetos-workers --test live -- --ignored --nocapture
//!
//! Models default to this Mac's fast tier; override with FLEETOS_WORKER_MODEL_<KIND>.

use std::time::Duration;

use fleetos_proto::AgentKind;
use fleetos_workers::{Command, Event, Outcome, Spec, asks_approval, spawn};
use tokio::time::timeout;

fn model(kind: AgentKind) -> Option<String> {
    if let Ok(m) = std::env::var(format!(
        "FLEETOS_WORKER_MODEL_{}",
        kind.as_str().to_uppercase()
    )) {
        return Some(m).filter(|m| !m.is_empty());
    }
    match kind {
        AgentKind::Claude => Some("claude-haiku-5-5".into()),
        AgentKind::Agy => Some("gemini-3.8-flash-low".into()),
        AgentKind::Opencode => Some("claude-agent/haiku".into()),
        AgentKind::Pi => Some("opencode-go/claude-haiku-5-5".into()),
        _ => None,
    }
}

async fn next_end(
    h: &mut fleetos_workers::Handle,
    log: &mut Vec<String>,
    approve: bool,
) -> Option<(Outcome, String)> {
    loop {
        let ev = timeout(Duration::from_secs(240), h.events.recv())
            .await
            .ok()??;
        log.push(format!("{ev:?}"));
        match ev {
            Event::TurnEnded {
                outcome,
                text,
                usage,
            } => {
                eprintln!("captured real turn end: outcome={outcome:?} usage={usage:?}");
                return Some((outcome, text));
            }
            Event::ApprovalNeeded { request, .. } if approve => {
                let _ = h.commands.send(Command::Answer {
                    request,
                    allow: true,
                    note: None,
                });
            }
            Event::Exited { .. } => return None,
            _ => {}
        }
    }
}

async fn exercise(kind: AgentKind, root: std::path::PathBuf) -> Result<String, String> {
    let cwd = root.join(kind.as_str());
    std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
    let mut h = spawn(&Spec {
        mcp_all: false,
        name: format!("{kind}.live.w1"),
        kind,
        program: kind.as_str().into(),
        cwd: cwd.clone(),
        model: model(kind),
        effort: None,
        resume: None,
        env: Vec::new(),
        mcp: None,
        user_mcp: Default::default(),
        bypass: false,
        args: Vec::new(),
    })
    .map_err(|e| e.to_string())?;
    let mut log = Vec::new();
    let token = format!("tok-{kind}-ok");
    h.commands
        .send(Command::Prompt(format!("Reply with exactly: {token}")))
        .map_err(|e| e.to_string())?;
    match next_end(&mut h, &mut log, false).await {
        Some((Outcome::Done, t)) if t.contains(&token) => {}
        other => return Err(format!("prompt: {other:?} log: {log:?}")),
    }
    let mut approvals = 0;
    if asks_approval(kind) {
        h.commands.send(Command::Prompt("Use your shell tool to run exactly this command: touch approved-file ; then reply DONE.".into()))
            .map_err(|e| e.to_string())?;
        let end = next_end(&mut h, &mut log, true).await;
        approvals = log
            .iter()
            .filter(|l| l.starts_with("ApprovalNeeded"))
            .count();
        if !cwd.join("approved-file").exists() || approvals == 0 {
            return Err(format!(
                "approval: {end:?} approvals={approvals} log: {log:?}"
            ));
        }
    }
    h.commands
        .send(Command::Prompt(
            "Do not use any tools. Write a 3000-word essay about the history of rivers, in plain text.".into(),
        ))
        .map_err(|e| e.to_string())?;
    tokio::time::sleep(Duration::from_secs(6)).await;
    h.commands
        .send(Command::Cancel)
        .map_err(|e| e.to_string())?;
    match next_end(&mut h, &mut log, false).await {
        Some((Outcome::Cancelled, _)) => {}
        other => {
            return Err(format!(
                "cancel: {other:?} log tail: {:?}",
                &log[log.len().saturating_sub(4)..]
            ));
        }
    }
    // The session survives a cancel.
    h.commands
        .send(Command::Prompt("Reply with exactly: after-cancel".into()))
        .map_err(|e| e.to_string())?;
    match next_end(&mut h, &mut log, false).await {
        Some((Outcome::Done, t)) if t.contains("after-cancel") => {}
        other => return Err(format!("after cancel: {other:?}")),
    }
    let _ = h.kill.send(());
    Ok(format!(
        "prompt ok, approvals {approvals}, cancel ok, next turn ok"
    ))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real agent CLIs and spends tokens"]
async fn every_driver_against_its_real_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kinds: Vec<AgentKind> = match std::env::var("FLEETOS_WORKER_KINDS") {
        Ok(v) if !v.is_empty() => v.split(',').map(|k| k.parse().expect("kind")).collect(),
        _ => AgentKind::ALL.to_vec(),
    };
    let tasks: Vec<_> = kinds
        .iter()
        .map(|k| (*k, tokio::spawn(exercise(*k, dir.path().to_path_buf()))))
        .collect();
    let mut failed = 0;
    for (k, t) in tasks {
        match t.await.expect("join") {
            Ok(s) => eprintln!("[ok] {k}: {s}"),
            Err(e) => {
                failed += 1;
                eprintln!("[FAIL] {k}: {}", e.chars().take(1500).collect::<String>());
            }
        }
    }
    assert_eq!(failed, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real agent CLIs and spends tokens"]
async fn resume_keeps_context_for_each_real_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kinds: Vec<AgentKind> = match std::env::var("FLEETOS_WORKER_KINDS") {
        Ok(v) if !v.is_empty() => v.split(',').map(|k| k.parse().expect("kind")).collect(),
        _ => AgentKind::ALL.to_vec(),
    };
    for kind in kinds {
        let cwd = dir.path().join(kind.as_str());
        std::fs::create_dir_all(&cwd).expect("create worker cwd");
        let spec = |resume| Spec {
            mcp_all: false,
            name: format!("{kind}.live.w1"),
            kind,
            program: kind.as_str().into(),
            cwd: cwd.clone(),
            model: model(kind),
            effort: None,
            resume,
            env: Vec::new(),
            mcp: None,
            user_mcp: Default::default(),
            bypass: false,
            args: Vec::new(),
        };
        let mut first = spawn(&spec(None)).expect("spawn");
        let mut session = None;
        let mut ended = false;
        let mut log = Vec::new();
        first
            .commands
            .send(Command::Prompt(
                "Remember the word plum. Reply only OK.".into(),
            ))
            .expect("send fact prompt");
        while let Some(ev) = timeout(Duration::from_secs(240), first.events.recv())
            .await
            .expect("initial turn timeout")
        {
            log.push(format!("{ev:?}"));
            match ev {
                Event::Ready {
                    session: Some(s), ..
                } => session = Some(s),
                Event::TurnEnded {
                    outcome: Outcome::Done,
                    ..
                } => {
                    ended = true;
                    break;
                }
                Event::Exited { .. } => break,
                _ => {}
            }
        }
        assert!(ended, "{kind} initial prompt failed: {log:?}");
        let session =
            session.unwrap_or_else(|| panic!("{kind} did not report a session id: {log:?}"));
        let _ = first.kill.send(());
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut resumed = spawn(&spec(Some(session.clone())))
            .unwrap_or_else(|e| panic!("{kind} resume spawn: {e}"));
        let mut saw_ready = false;
        resumed
            .commands
            .send(Command::Prompt(
                "What word did I ask you to remember? Reply with only that word.".into(),
            ))
            .expect("send recall prompt");
        let mut answer = None;
        while let Some(ev) = timeout(Duration::from_secs(240), resumed.events.recv())
            .await
            .expect("resumed turn timeout")
        {
            match ev {
                Event::Ready {
                    session: Some(s), ..
                } => {
                    assert_eq!(s, session);
                    saw_ready = true;
                }
                Event::TurnEnded { outcome, text, .. } => {
                    answer = Some((outcome, text));
                    break;
                }
                Event::Exited { stderr, .. } => panic!("{kind} exited: {stderr}"),
                _ => {}
            }
        }
        let (outcome, answer) = answer.expect("resumed turn");
        assert!(saw_ready, "{kind} did not report resumed session");
        assert_eq!(outcome, Outcome::Done, "{kind}: {answer}");
        assert!(
            answer.to_lowercase().contains("plum"),
            "{kind} forgot context: {answer}"
        );
        let _ = resumed.kill.send(());
        eprintln!("[ok] {kind}: resumed {session} and recalled plum");
    }
}

/// Each real CLI reads, edits and runs a failing command, its raw lines kept in
/// `FLEETOS_WORKER_RECORD/<kind>.jsonl`: where the fixtures of tool results come from
/// (specs/conversation.md R-008).
///
///     FLEETOS_WORKER_RECORD=/some/dir cargo test -p fleetos-workers --test live -- --ignored tool_calls
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real agent CLIs and spends tokens"]
async fn tool_calls_of_every_real_cli() {
    use std::os::unix::fs::PermissionsExt;
    let Ok(to) = std::env::var("FLEETOS_WORKER_RECORD") else { return };
    let to = std::path::PathBuf::from(to);
    let kinds: Vec<AgentKind> = match std::env::var("FLEETOS_WORKER_KINDS") {
        Ok(v) if !v.is_empty() => v.split(',').map(|k| k.parse().expect("kind")).collect(),
        _ => AgentKind::ALL.to_vec(),
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |kind: AgentKind| {
        let (to, cwd) = (to.clone(), dir.path().join(kind.as_str()));
        async move {
            std::fs::create_dir_all(&cwd).expect("dir");
            std::fs::write(cwd.join("a.txt"), "one\ntwo\n").expect("file");
            let tee = cwd.join("tee.sh");
            let file = to.join(format!("{kind}.jsonl"));
            let _ = std::fs::remove_file(&file);
            std::fs::write(&tee, format!("#!/bin/bash\n{kind} \"$@\" | tee -a '{}'\n", file.display())).expect("tee");
            std::fs::set_permissions(&tee, std::fs::Permissions::from_mode(0o755)).expect("mode");
            let mut h = spawn(&Spec {
                mcp_all: false,
                name: format!("{kind}.live.w1"),
                kind,
                program: tee.display().to_string(),
                cwd: cwd.clone(),
                model: model(kind),
                effort: None,
                resume: None,
                env: Vec::new(),
                mcp: None,
                user_mcp: Default::default(),
                bypass: false,
                args: Vec::new(),
            })
            .expect("spawn");
            let _ = h.commands.send(Command::Prompt(
                "Do exactly these steps, one tool call each, in order. 1: read the file a.txt with your file reading tool. \
                 2: with your file editing tool change the word two to three in a.txt. 3: with your shell tool run exactly: \
                 echo out; echo err >&2; exit 3. That command fails on purpose, do not retry it. Then reply DONE."
                    .into(),
            ));
            let mut log = Vec::new();
            let end = next_end(&mut h, &mut log, true).await;
            let _ = h.kill.send(());
            eprintln!("== {kind}: {end:?}\n{}", log.join("\n"));
        }
    };
    let all: Vec<_> = kinds.into_iter().map(|k| tokio::spawn(run(k))).collect();
    for t in all {
        let _ = t.await;
    }
}
