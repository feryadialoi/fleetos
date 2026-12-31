//! A Claude session started with channels on gets its mail pushed in the moment it arrives
//! (specs/messaging.md R-007, R-008): a real daemon and real `fleetos mcp` servers.

mod common;

use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp};
use serde_json::{Value, json};

const CHANNEL: &str = "notifications/claude/channel";

fn name(m: &mut Mcp) -> String {
    m.tool("fleetos_whoami", json!({}))["name"]
        .as_str()
        .expect("name")
        .to_owned()
}

fn setup() -> (tempfile::TempDir, std::path::PathBuf, DaemonGuard) {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let guard = DaemonGuard::new(&home);
    (dir, home, guard)
}

// spec: messaging.AC-007
// spec: messaging.AC-008
#[test]
fn a_channel_session_gets_a_tell_pushed_at_once() {
    let (dir, home, _guard) = setup();
    let mut me = Mcp::start_with_env(&home, "claude", "p", dir.path(), &[("FLEETOS_CHANNEL", "1")]);
    assert_eq!(
        me.init["capabilities"]["experimental"]["claude/channel"],
        json!({}),
        "{}",
        me.init
    );
    let my_name = name(&mut me);
    let mut peer = Mcp::start(&home, "codex", "q", dir.path());
    let peer_name = name(&mut peer);

    let sent = Instant::now();
    peer.tool("fleetos_send", json!({ "to": my_name, "text": "PUSH-1 the build is green" }));
    let note = me
        .notification(CHANNEL, Duration::from_secs(2))
        .expect("the message pushed within 2 s");
    assert!(sent.elapsed() < Duration::from_secs(2));
    let content = note["params"]["content"].as_str().expect("content");
    assert!(
        content.contains(&format!("Message from {peer_name}. No answer needed.\nPUSH-1 the build is green")),
        "{content}"
    );
    assert_eq!(note["params"]["meta"]["from"], json!(peer_name));
    // Marked read: the inbox does not hand it over again.
    let inbox = me.tool("fleetos_inbox", json!({}));
    assert!(!inbox.to_string().contains("PUSH-1"), "{inbox}");
}

// spec: messaging.AC-015
#[test]
fn mail_never_goes_to_a_connection_that_is_gone() {
    let (dir, home, _guard) = setup();
    let on = ("FLEETOS_CHANNEL", "1");
    let mut me = Mcp::start_with_env(&home, "agentos", "p", dir.path(), &[on]);
    let my_name = name(&mut me);
    // It waits for mail when it is stopped.
    std::thread::sleep(Duration::from_millis(500));
    drop(me);
    let again = [on, ("FLEETOS_ENDPOINT", my_name.as_str())];
    let mut me = Mcp::start_with_env(&home, "agentos", "p", dir.path(), &again);
    assert_eq!(name(&mut me), my_name);
    std::thread::sleep(Duration::from_millis(500));
    let mut peer = Mcp::start(&home, "codex", "q", dir.path());
    // Twice: each of them could take one.
    for text in ["PUSH-3", "PUSH-4"] {
        peer.tool("fleetos_send", json!({ "to": my_name, "text": text }));
        let note = me.notification(CHANNEL, Duration::from_secs(2));
        let note = note.unwrap_or_else(|| panic!("{text} is lost"));
        assert!(note.to_string().contains(text), "{note}");
    }
}

// spec: messaging.AC-009
#[test]
fn a_session_without_channels_is_never_pushed_to() {
    let (dir, home, _guard) = setup();
    let mut me = Mcp::start(&home, "claude", "p", dir.path());
    assert_eq!(me.init["capabilities"]["experimental"], Value::Null, "{}", me.init);
    let my_name = name(&mut me);
    let mut peer = Mcp::start(&home, "codex", "q", dir.path());
    peer.tool("fleetos_send", json!({ "to": my_name, "text": "PUSH-2 later" }));
    assert!(me.notification(CHANNEL, Duration::from_secs(1)).is_none());
    let inbox = me.tool("fleetos_inbox", json!({}));
    assert!(inbox.to_string().contains("PUSH-2"), "still unread: {inbox}");
}
