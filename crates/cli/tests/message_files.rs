//! Pictures and files in a message (specs/message-files.md) against a real daemon and its page.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, write_script};

/// Asks to read the first file its prompt names, and notes the answer. A prompt with "other"
/// asks for a file nobody sent.
const CLAUDE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r line
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in *'"type":"user"'*)
    printf '%s\n' "$line" >> "$GOT"
    path=$(printf '%s' "$line" | grep -o '/[^"\\ ]*/files/[^"\\ ]*' | head -1)
    case "$line" in *other*) path=/etc/hosts;; esac
    say "{\"type\":\"control_request\",\"request_id\":\"r1\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"Read\",\"input\":{\"file_path\":\"$path\"}}}"
    read -r answer
    printf '%s\n' "$answer" >> "$ANSWERS"
    say '{"type":"result","subtype":"success","is_error":false,"result":"Read it."}';;
  esac
done
"#;

struct Stopped(Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fleet {
    dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
    client: Client,
    _daemon: Stopped,
    _guard: DaemonGuard,
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Fleet {
    fn new() -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        std::fs::create_dir_all(&home).expect("home");
        let claude = dir.path().join("claude.sh");
        write_script(&claude, CLAUDE);
        let config = format!("[wake]\nenabled = false\n[workers]\nterminal = []\n[programs]\nclaude = \"{}\"\n", claude.display());
        std::fs::write(home.join("config.toml"), config).expect("config");
        let guard = DaemonGuard::new(&home);
        let daemon = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("daemon")
            .env("FLEETOS_HOME", &home)
            .env("CLAUDE_CONFIG_DIR", dir.path().join("claude"))
            .env("GOT", dir.path().join("got"))
            .env("ANSWERS", dir.path().join("answers"))
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = Client::new(Paths::new(&home));
        let fleet = Fleet { dir, rt, client, _daemon: Stopped(daemon), _guard: guard };
        wait_for("the daemon answering", || fleet.call("ping", json!(null)).is_ok());
        fleet
    }

    fn call(&self, method: &'static str, params: Value) -> Result<Value, String> {
        self.rt.block_on(self.client.call(method, params)).map_err(|e| e.to_string())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn spawn(&self) -> String {
        let w = self.call("spawn", json!({ "as": "human", "kind": "claude", "name": "shop", "cwd": self.dir.path() }));
        w.expect("spawn")["name"].as_str().expect("a name").to_owned()
    }

    /// Put `bytes` in two pieces, as the page puts a large file.
    fn put(&self, name: &str, bytes: &[u8]) -> Value {
        let (first, rest) = bytes.split_at(bytes.len() / 2);
        let put = |id: &Value, part: &[u8], last: bool| {
            let p = json!({ "as": "human", "op": "put", "name": name, "id": id, "data": STANDARD.encode(part), "last": last });
            self.call("files", p).expect("put")
        };
        let id = put(&Value::Null, first, false)["id"].clone();
        put(&id, rest, true)
    }

    /// Give `worker` a task that asks before each step, and wait for its end.
    fn task(&self, worker: &str, prompt: &str, files: &[Value]) -> Value {
        let p = json!({ "as": "human", "worker": worker, "prompt": prompt, "policy": "ask", "files": files });
        let task = self.call("dispatch", p).expect("dispatch")["task"].clone();
        wait_for("the end of the task or its question", || {
            let state = self.call("result", json!({ "task": task })).expect("task")["state"].clone();
            matches!(state.as_str(), Some("done" | "failed" | "awaiting_approval"))
        });
        task
    }

    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.path(name)).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    /// The path the worker's last prompt named.
    fn named(&self) -> PathBuf {
        let got = self.lines("got").pop().expect("a prompt");
        let from = got.find("- /").expect("a path") + 2;
        let end = got[from..].find(['"', '\\']).expect("its end");
        PathBuf::from(&got[from..from + end])
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot much of a picture, but its bytes count";

// spec: message-files.AC-001
// spec: message-files.AC-002
#[test]
fn a_worker_gets_the_path_of_a_picture_and_reads_it_without_asking() {
    let fleet = Fleet::new();
    let w = fleet.spawn();
    let put = fleet.put("shot one.png", PNG);
    assert_eq!((&put["name"], &put["type"], &put["size"]), (&json!("shot-one.png"), &json!("image/png"), &json!(PNG.len())));
    let task = fleet.task(&w, "What is wrong here?", &[put["id"].clone()]);
    assert_eq!(fleet.call("result", json!({ "task": task })).expect("task")["state"], json!("done"), "somebody was asked");
    let path = fleet.named();
    assert!(path.starts_with(fleet.path("h/files")), "{path:?}");
    assert_eq!(std::fs::read(&path).expect("the file"), PNG);
    assert!(fleet.lines("answers")[0].contains("\"behavior\":\"allow\""), "{:?}", fleet.lines("answers"));
    assert_eq!(fleet.call("approvals", json!({})).expect("approvals"), json!([]));
    // The event of the message says its words as they were typed, and names the file.
    let events = fleet.call("talk", json!({ "as": "human", "worker": w })).expect("talk")["events"].clone();
    let told = events.as_array().into_iter().flatten().find(|e| e["kind"] == json!("dispatched")).expect("dispatched").clone();
    assert_eq!(told["data"]["prompt"], json!("What is wrong here?"));
    assert_eq!(told["data"]["files"], json!([{ "id": put["id"], "name": "shot-one.png", "type": "image/png", "size": PNG.len() }]));
    // A file nobody sent is asked about as always.
    let second = fleet.task(&w, "Now the other one", &[]);
    assert_eq!(fleet.call("result", json!({ "task": second })).expect("task")["state"], json!("awaiting_approval"));
}

#[test]
fn only_the_person_puts_and_sends_files_and_only_so_many() {
    let fleet = Fleet::new();
    let w = fleet.spawn();
    let by_agent = fleet.call("files", json!({ "as": "claude.x.1", "op": "put", "name": "a", "data": "", "last": true }));
    assert!(by_agent.is_err_and(|e| e.contains("human")), "an agent put a file");
    let id = fleet.put("a.txt", b"words")["id"].clone();
    let many: Vec<Value> = std::iter::repeat_n(id.clone(), 11).collect();
    let dispatch = |files: Vec<Value>| fleet.call("dispatch", json!({ "as": "human", "worker": w, "prompt": "Read", "files": files }));
    assert!(dispatch(many).is_err_and(|e| e.contains("10 files")), "eleven files");
    assert!(dispatch(vec![json!("../../etc/passwd")]).is_err(), "a path for an id");
    // Past 10 MiB the file is refused and nothing of it stays.
    let piece = vec![7u8; 1 << 20];
    let mut at = Value::Null;
    let mut refused = None;
    for _ in 0..11 {
        let p = json!({ "as": "human", "op": "put", "name": "big", "id": at, "data": STANDARD.encode(&piece), "last": false });
        match fleet.call("files", p) {
            Ok(v) => at = v["id"].clone(),
            Err(e) => refused = Some(e),
        }
    }
    assert!(refused.is_some_and(|e| e.contains("10 MiB")));
    assert!(!fleet.path("h/files").join(at.as_str().expect("an id")).exists());
}

#[test]
fn the_files_of_a_task_go_when_it_is_forgotten() {
    let fleet = Fleet::new();
    let w = fleet.spawn();
    let id = fleet.put("a.txt", b"words")["id"].clone();
    let task = fleet.task(&w, "Read it", &[id]);
    let path = fleet.named();
    fleet.call("prune", json!({ "as": "human" })).expect("prune");
    assert!(path.exists(), "its task is still known");
    fleet.call("kill", json!({ "as": "human", "worker": w })).expect("kill");
    wait_for("the worker's end", || {
        let pruned = fleet.call("prune", json!({ "as": "human" })).expect("prune");
        pruned["pruned"] == json!([w])
    });
    assert!(fleet.call("result", json!({ "task": task })).is_err());
    assert!(!path.exists(), "{path:?} stayed");
}

/// The status, headers and bytes of one request to the page.
fn ask(host: &str, token: &str, method: &str, path: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(host).expect("connect");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: {host}\r\nx-fleetos-ui: page\r\nx-fleetos-token: {token}\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).expect("head");
    s.write_all(body).expect("body");
    let mut all = Vec::new();
    s.read_to_end(&mut all).expect("an answer");
    let cut = all.windows(4).position(|w| w == b"\r\n\r\n").expect("headers");
    let head = String::from_utf8_lossy(&all[..cut]).to_lowercase();
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).expect("a status");
    (status, head, all[cut + 4..].to_vec())
}

// spec: message-files.AC-005
#[test]
fn the_page_gets_pictures_as_pictures_and_anything_that_could_run_as_a_download() {
    let fleet = Fleet::new();
    let mut web = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["console", "--web", "--no-open", "--port", "0"])
        .env("FLEETOS_HOME", fleet.path("h"))
        .env_remove("FLEETOS_ENDPOINT")
        .env_remove("FLEETOS_WORKER")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("web");
    let mut out = BufReader::new(web.stdout.take().expect("stdout"));
    let _web = Stopped(web);
    let mut line = String::new();
    out.read_line(&mut line).expect("its address");
    let (host, token) = line.trim().split_once("http://").and_then(|(_, at)| at.split_once("/#t=")).expect("address");
    // Larger than one piece of a put and of a get.
    let mut picture = PNG.to_vec();
    picture.resize(1_500_000, 9);
    let put = |name: &str, bytes: &[u8]| -> Value {
        let (status, _, body) = ask(host, token, "POST", &format!("/api/file?name={name}"), bytes);
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).expect("json")
    };
    let got = |id: &Value| ask(host, token, "GET", &format!("/api/file?id={}&t={token}", id.as_str().expect("an id")), b"");
    let (status, head, bytes) = got(&put("shot.png", &picture)["id"]);
    assert_eq!(status, 200);
    assert!(head.contains("content-type: image/png") && head.contains("content-disposition: inline"), "{head}");
    assert!(head.contains("x-content-type-options: nosniff"), "{head}");
    assert!(bytes == picture, "{} bytes of {}", bytes.len(), picture.len());
    for (name, text) in [("x.svg", "<svg onload='alert(1)'/>"), ("x.html", "<script>alert(1)</script>")] {
        let (status, head, _) = got(&put(name, text.as_bytes())["id"]);
        assert_eq!(status, 200);
        assert!(head.contains("content-type: application/octet-stream"), "{head}");
        assert!(head.contains("content-disposition: attachment"), "{head}");
        assert!(head.contains("sandbox"), "{head}");
    }
    let (status, _, _) = ask(host, "wrong", "GET", "/api/file?id=0", b"");
    assert_eq!(status, 401);
}

#[test]
fn an_upload_cut_off_a_wrong_type_and_a_name_with_folders_are_harmless() {
    let f = Fleet::new();
    let worker = f.spawn();
    let put = |name: &str, bytes: &[u8], last: bool| {
        let p = json!({ "as": "human", "op": "put", "name": name, "data": STANDARD.encode(bytes), "last": last });
        f.call("files", p).expect("put")
    };
    let cut = put("half.txt", b"half", false)["id"].clone();
    let p = json!({ "as": "human", "worker": worker, "prompt": "x", "files": [cut] });
    assert!(f.call("dispatch", p).is_err(), "an unfinished file was sent");
    for id in [json!("no-such-file"), json!("../../etc/passwd")] {
        let p = json!({ "as": "human", "worker": worker, "prompt": "x", "files": [id] });
        assert!(f.call("dispatch", p).is_err(), "{id}");
    }
    // The type is what the bytes are, not what the name says.
    let not = put("shot.png", b"#!/bin/sh\nrm -rf /\n", true);
    assert_ne!(not["type"], "image/png", "{not}");
    let named = put("../../../.ssh/authorized keys", b"k", true);
    let name = named["name"].as_str().expect("a name");
    assert!(!name.contains('/') && !name.starts_with('.'), "{named}");
    let kept = f.path("h").join("files").join(named["id"].as_str().expect("id")).join(name);
    assert_eq!(std::fs::read(kept).expect("kept in its own folder"), b"k");
}
