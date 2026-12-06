//! Warm answerers (DESIGN.md section 16.9): a woken agent's process is kept for the next ask.
//!
//! The daemon, the asker's `fleetos mcp` and the answerer's `fleetos mcp` are real. The answering
//! CLI is a script set through `[programs]` that speaks Claude's stream-json when started as a
//! persistent process and Claude's `-p` JSON when started headless. Every answer names the
//! process and the turn that gave it, so the checks are on which process answered and in which
//! order, never on how long anything took.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, write_script};
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

/// A stand-in `claude`. Persistent (`--input-format stream-json`): it starts the fleetos server
/// named in its `--mcp-config`, as Claude does, answers `initialize`, and ends each turn with
/// `warm <pid> turn <n>`; a prompt containing `relay` first sends a tell through its fleetos
/// server. It stays up until its stdin closes. Headless: one `-p` JSON answer, `cold`.
/// A prompt containing `use-tools` asks approval for `Bash` and for a fleetos tool, as Claude
/// does with `--permission-prompt-tool stdio`, and answers with what it was told.
/// `persistent` is what the persistent mode does: `serve`, or a shell line to run instead.
fn claude_script(dir: &Path, home: &Path, persistent: &str) -> PathBuf {
    let serve = r#"
  ep=$(printf '%s' "$*" | sed -n 's/.*"FLEETOS_ENDPOINT":"\([^"]*\)".*/\1/p')
  case " $* " in *" --resume sess-1 "*) how=resumed ;; *) how=fresh ;; esac
  echo "start $$ $ep $how" >> "$LOG"
  fifo="$DIR/mcp-$$.in"; out="$DIR/mcp-$$.out"; mkfifo "$fifo"
  FLEETOS_HOME="$CHOME" FLEETOS_ENDPOINT="$ep" FLEETOS_HOPS=1 "$FLEETOS" mcp --kind claude --project w < "$fifo" > "$out" 2>/dev/null &
  exec 3> "$fifo"
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}' >&3
  n=0
  while IFS= read -r line; do
    case "$line" in
      *fleetos-init*) echo '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init","response":{}}}' ;;
      *'"subtype":"interrupt"'*)
        echo "interrupted" >> "$LOG"
        echo '{"type":"result","subtype":"error_during_execution","is_error":true,"result":""}' ;;
      *'"type":"user"'*)
        n=$((n+1))
        case "$line" in *relay*)
          id=$((n+100))
          printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"method\":\"tools/call\",\"params\":{\"name\":\"fleetos_send\",\"arguments\":{\"to\":\"pi.w.1\",\"text\":\"relayed\"}}}" >&3
          until grep -q "\"id\":$id" "$out"; do sleep 0.05; done ;;
        esac
        # A turn that runs until it is interrupted.
        case "$line" in *hold-turn*) continue ;; esac
        case "$line" in *decline-it*)
          id=$((n+300))
          mid=$(printf '%s' "$line" | sed -n 's/.*message_id \([0-9a-f-]*\).*/\1/p')
          printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"method\":\"tools/call\",\"params\":{\"name\":\"fleetos_reply\",\"arguments\":{\"message_id\":\"$mid\",\"text\":\"not mine\",\"status\":\"declined\"}}}" >&3
          until grep -q "\"id\":$id" "$out"; do sleep 0.05; done ;;
        esac
        case "$line" in *report-progress*)
          id=$((n+200))
          printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"method\":\"tools/call\",\"params\":{\"name\":\"fleetos_progress\",\"arguments\":{\"text\":\"half way\"}}}" >&3
          until grep -q "\"id\":$id" "$out"; do sleep 0.05; done
          echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu1","name":"Read","input":{"file_path":"/src/lib.rs"}}]}}'
          until [ -e "$DIR/progress-gate" ]; do sleep 0.05; done ;;
        esac
        case "$line" in *use-tools*)
          verdicts=""
          for tool in Bash mcp__fleetos__fleetos_peers; do
            echo "{\"type\":\"control_request\",\"request_id\":\"r-$tool\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"$tool\",\"input\":{\"command\":\"touch x\"},\"tool_use_id\":\"t\"}}"
            IFS= read -r answer
            case "$answer" in *'"behavior":"allow"'*) verdicts="$verdicts $tool=allow" ;; *'"behavior":"deny"'*) verdicts="$verdicts $tool=deny" ;; *) verdicts="$verdicts $tool=?" ;; esac
          done
          echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"approvals:$verdicts\"}"
          continue ;;
        esac
        echo '{"type":"system","subtype":"init","session_id":"sess-1","model":"script"}'
        echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"warm $$ turn $n\"}" ;;
    esac
  done"#;
    let body = format!(
        r#"#!/bin/sh
LOG='{log}'; DIR='{dir}'; CHOME='{home}'; FLEETOS='{fleetos}'
case " $* " in
*" --input-format "*)
  {persistent}
  ;;
*)
  echo "oneshot" >> "$LOG"
  echo '{{"result":"cold","session_id":"sess-1","is_error":false}}'
  ;;
esac
"#,
        log = dir.join("claude.log").display(),
        dir = dir.display(),
        home = home.display(),
        fleetos = env!("CARGO_BIN_EXE_fleetos"),
        persistent = if persistent == "serve" {
            serve
        } else {
            persistent
        },
    );
    let path = dir.join("claude.sh");
    write_script(&path, &body);
    path
}

/// Fields drop in this order: the asking `fleetos mcp`, then the daemon, then the directory, so
/// no `fleetos mcp` is left to start a daemon in a deleted home.
struct Setup {
    asker: Mcp,
    _guard: DaemonGuard,
    home: PathBuf,
    log: PathBuf,
    _dir: tempfile::TempDir,
}

fn setup(persistent: &str, config: &str) -> Setup {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("c");
    std::fs::create_dir_all(&home).expect("home");
    let claude = claude_script(&root, &home, persistent);
    // A headless codex: one agent_message, in the shape `codex exec --json` prints.
    let codex = root.join("codex.sh");
    write_script(
        &codex,
        "#!/bin/sh\necho '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"cold-codex\"}}'\n",
    );
    std::fs::write(
        home.join("config.toml"),
        format!(
            "{config}\n[programs]\nclaude = \"{}\"\ncodex = \"{}\"\n",
            claude.display(),
            codex.display()
        ),
    )
    .expect("config");
    let guard = DaemonGuard::new(&home);
    let work = root.join("w");
    std::fs::create_dir_all(&work).expect("work");
    let asker = Mcp::start(&home, "pi", "w", &work);
    Setup {
        log: root.join("claude.log"),
        _dir: dir,
        home,
        asker,
        _guard: guard,
    }
}

/// Ask and wait in one call; returns the reply message.
fn ask(m: &mut Mcp, to: &str, text: &str) -> Value {
    let r = m.tool("fleetos_ask", json!({ "to": to, "text": text, "wait_s": 50 }));
    assert_eq!(r["woken"], json!(true), "{r}");
    let reply = r["messages"][0].clone();
    assert_eq!(reply["kind"], json!("reply"), "{r}");
    reply
}

/// `warm <pid> turn <n>` as (pid, n).
fn warm(reply: &Value) -> (String, u32) {
    let text = reply["text"].as_str().expect("text");
    let words: Vec<&str> = text.split(' ').collect();
    assert!(
        words.len() == 4 && words[0] == "warm" && words[2] == "turn",
        "not a warm answer: {text}"
    );
    (words[1].to_owned(), words[3].parse().expect("turn number"))
}

/// `pid`, or `-pgid` for a whole process group.
fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", "--", pid])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn log_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_next_ask_goes_to_the_same_warm_process() {
    let mut s = setup("serve", "[limits]\nmax_concurrent_wakes = 1");
    let first = ask(&mut s.asker, "claude", "one");
    let (pid, turn) = warm(&first);
    assert_eq!(turn, 1);
    let endpoint = first["from"].as_str().expect("from").to_owned();
    assert_eq!(endpoint, "claude.w.1");

    // Its fleetos server registers as that endpoint, as a headless woken turn's does.
    until("the warm endpoint to be live", || {
        let peers = s.asker.tool("fleetos_peers", json!({ "kind": "claude" }));
        peers[0]["name"] == json!(endpoint) && peers[0]["live"] == json!(true)
    });

    // A second ask to the bare kind: the same process, its next turn, no new endpoint.
    let second = ask(&mut s.asker, "claude", "two");
    assert_eq!(warm(&second), (pid.clone(), 2));
    assert_eq!(second["from"], json!(endpoint));
    // And one to the endpoint by name.
    let third = ask(&mut s.asker, &endpoint, "three");
    assert_eq!(warm(&third), (pid.clone(), 3));
    assert_eq!(log_lines(&s.log), [format!("start {pid} {endpoint} fresh")]);

    // A tell wakes nobody, warm or not: the endpoint is live only as an answerer.
    let told = s.asker.request(
        "tools/call",
        json!({ "name": "fleetos_send", "arguments": { "to": endpoint, "text": "fyi" } }),
    );
    assert_eq!(told["isError"], json!(true), "{told}");
    let why = told["content"][0]["text"].as_str().expect("text");
    assert_eq!(why, format!("no_live_endpoint: {endpoint} is not live"));

    // Permissions are those of the headless turn: an approval request is denied, unless it is
    // for a fleetos tool.
    let approvals = ask(&mut s.asker, &endpoint, "use-tools");
    assert_eq!(
        approvals["text"],
        json!("approvals: Bash=deny mcp__fleetos__fleetos_peers=allow")
    );

    // The idle warm process holds no wake slot: with max_concurrent_wakes = 1 another kind is
    // still woken (headless, as codex always is).
    let other = ask(&mut s.asker, "codex", "anyone?");
    assert_eq!(other["text"], json!("cold-codex"));

    // Hops: what the warm endpoint sends while it answers an ask carries that ask's hops plus
    // one, though its fleetos server started with the first ask's.
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = Client::new(Paths::new(&s.home));
    let call =
        |method: &str, params: Value| rt.block_on(client.call(method, params)).expect(method);
    let relayed = call(
        "send",
        json!({ "as": "pi.w.1", "to": endpoint, "kind": "ask", "text": "relay this",
                "hops": 3, "wait_s": 50 }),
    );
    assert_eq!(relayed["messages"][0]["kind"], json!("reply"), "{relayed}");
    let log = call("log", json!({ "limit": 100 }));
    let tell = log
        .as_array()
        .and_then(|l| l.iter().find(|m| m["body"]["text"] == json!("relayed")))
        .expect("the relayed tell");
    assert_eq!(tell["hops"], json!(4), "{tell}");
    assert_eq!(tell["from"], json!(endpoint), "{tell}");

    // Asks to one endpoint are answered one at a time, in the order they were sent.
    let threads: Vec<Value> = ["a", "b", "c"]
        .iter()
        .map(|text| {
            let sent = call(
                "send",
                json!({ "as": "pi.w.1", "to": endpoint, "kind": "ask", "text": text }),
            );
            sent["thread"].clone()
        })
        .collect();
    let turns: Vec<u32> = threads
        .iter()
        .map(|thread| {
            let back = s
                .asker
                .tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 50 }));
            let (answered_by, turn) = warm(&back["messages"][0]);
            assert_eq!(answered_by, pid);
            turn
        })
        .collect();
    assert_eq!(turns, [6, 7, 8]);
    assert_eq!(
        log_lines(&s.log).len(),
        1,
        "one process answered everything"
    );

    // The daemon stops: the warm process goes with it, with its children (its fleetos server):
    // the whole process group it leads.
    let group = format!("-{pid}");
    assert!(alive(&group));
    common::stop_daemon(&s.home);
    until("the warm process group to end with the daemon", || {
        !alive(&group)
    });
}

#[test]
fn a_warm_answerer_reports_progress_on_the_ask_it_answers() {
    let mut s = setup("serve", "");
    let first = ask(&mut s.asker, "claude", "one");
    let endpoint = first["from"].as_str().expect("from").to_owned();
    let sent = s.asker.tool(
        "fleetos_ask",
        json!({ "to": endpoint, "text": "report-progress" }),
    );
    let thread = sent["thread"].clone();
    let peek = |m: &mut Mcp| m.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 0 }));
    // Its fleetos server names no ask: the one its current turn answers is meant.
    until("the progress line", || {
        peek(&mut s.asker)["progress"] == json!("half way")
    });
    assert_eq!(peek(&mut s.asker)["state"], json!("read"));
    // And what the turn is doing, from its own events: alive, and its last tool call.
    until("the tool call", || {
        peek(&mut s.asker)["answering"]["doing"]
            .as_str()
            .is_some_and(|d| d.starts_with("Read"))
    });
    let answering = peek(&mut s.asker)["answering"].clone();
    assert!(answering["for_s"].is_u64(), "{answering}");
    assert!(answering["quiet_s"].is_u64(), "{answering}");
    let gate = s.log.parent().expect("dir").join("progress-gate");
    std::fs::write(gate, "").expect("gate");
    let back = s
        .asker
        .tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 50 }));
    assert_eq!(warm(&back["messages"][0]).1, 2, "{back}");
    // The turn ended: nothing is answering any more.
    assert_eq!(peek(&mut s.asker).get("answering"), None);
}

#[test]
fn a_woken_answerer_declines_with_fleetos_reply_and_its_final_text_is_not_sent_too() {
    let mut s = setup("serve", "");
    let first = ask(&mut s.asker, "claude", "one");
    let endpoint = first["from"].as_str().expect("from").to_owned();
    let declined = ask(&mut s.asker, &endpoint, "decline-it");
    assert_eq!(declined["status"], json!("declined"), "{declined}");
    assert_eq!(declined["text"], json!("not mine"));
    let thread = declined["thread"].clone();

    // Asks to one endpoint are answered in order: once the next one is answered, the declined
    // turn has ended, and its final text was not posted as a second reply.
    let next = ask(&mut s.asker, &endpoint, "three");
    assert_eq!(warm(&next).1, 3);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let log = rt
        .block_on(Client::new(Paths::new(&s.home)).call("log", json!({ "thread": thread })))
        .expect("log");
    let replies = log
        .as_array()
        .expect("list")
        .iter()
        .filter(|m| m["kind"] != json!("ask"))
        .count();
    assert_eq!(replies, 1, "{log}");
}

#[test]
fn a_warm_turn_past_its_deadline_is_cancelled_and_the_process_stays_warm() {
    let mut s = setup("serve", "");
    let first = ask(&mut s.asker, "claude", "one");
    let (pid, _) = warm(&first);
    let endpoint = first["from"].as_str().expect("from").to_owned();
    let r = s.asker.tool(
        "fleetos_ask",
        json!({ "to": endpoint, "text": "hold-turn", "deadline_s": 1, "wait_s": 50 }),
    );
    assert_eq!(r["messages"][0]["code"], json!("timeout"), "{r}");
    let next = ask(&mut s.asker, &endpoint, "three");
    assert_eq!(warm(&next), (pid, 3), "the same process took the next ask");
    assert!(log_lines(&s.log).contains(&"interrupted".to_owned()));

    // Every warm turn is measured as a wake that started and ended: three wakes, the one cut
    // at its deadline a failure (outcome timeout), and a turn time for the others.
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let stats = rt
        .block_on(Client::new(Paths::new(&s.home)).call("stats", json!({ "since": "1h" })))
        .expect("stats");
    let wakes = &stats["wakes"];
    assert_eq!((&wakes["count"], &wakes["failures"]), (&json!(3), &json!(1)), "{wakes}");
    assert!(wakes["p50_ms"].as_i64().is_some(), "{wakes}");
}

#[test]
fn an_idle_warm_process_ends_and_the_next_ask_resumes_its_session() {
    let mut s = setup("serve", "[wake]\nwarm_s = 1");
    let first = ask(&mut s.asker, "claude", "one");
    let (pid, _) = warm(&first);
    let endpoint = first["from"].as_str().expect("from").to_owned();
    until("the idle warm process to end", || !alive(&pid));
    until("its endpoint to go idle", || {
        let peers = s.asker.tool("fleetos_peers", json!({ "kind": "claude" }));
        peers[0]["live"] == json!(false)
    });

    // The endpoint is woken again: a new process, on the session the first one reported.
    let again = ask(&mut s.asker, &endpoint, "two");
    let (new_pid, turn) = warm(&again);
    assert_ne!(new_pid, pid);
    assert_eq!(turn, 1);
    assert_eq!(
        log_lines(&s.log),
        [
            format!("start {pid} {endpoint} fresh"),
            format!("start {new_pid} {endpoint} resumed"),
        ]
    );
}

#[test]
fn a_warm_process_that_fails_falls_back_to_the_one_shot_turn() {
    let mut s = setup("echo \"start $$\" >> \"$LOG\"; exit 1", "");
    let reply = ask(&mut s.asker, "claude", "one");
    assert_eq!(reply["text"], json!("cold"));
    let log = log_lines(&s.log);
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log[0].starts_with("start "), "{log:?}");
    assert_eq!(log[1], "oneshot");
}

#[test]
fn warm_s_zero_keeps_every_wake_one_shot() {
    let mut s = setup("serve", "[wake]\nwarm_s = 0");
    for text in ["one", "two"] {
        let reply = ask(&mut s.asker, "claude", text);
        assert_eq!(reply["text"], json!("cold"));
    }
    assert_eq!(log_lines(&s.log), ["oneshot", "oneshot"]);
}
