//! The browser of an agent (specs/browser.md): Chrome without a window, on the computer of the
//! agent, and its picture for the page.
//!
//! A `browser {agent, width, height}` request on the socket starts as one JSON-RPC request and
//! its one response, as `attach` does. After a good response the connection carries frames both
//! ways, `[kind u8][len u32 big-endian][data]`. From fleetosd: kind 0 a JPEG picture, kind 1 a
//! JSON text (`{at, title}`, `{part}` or `{error}`), kind 2 why it closes, when it is on a joined
//! computer whose connection was lost. To fleetosd: kind 1, a JSON command of the page.
//!
//! One Chrome per agent, shared by the pages that look at it. It speaks the Chrome DevTools
//! Protocol over a pipe (file descriptors 3 and 4, messages end with a NUL byte), so it has no
//! port anyone could reach. Its profile is a new, empty folder that goes when it closes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use fleetos_mesh::{Connection, Open};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use super::Daemon;
use super::owner;
use crate::rpc::RpcError;

/// Lock a mutex that a panic elsewhere may have poisoned: what it holds is still whole.
trait Locked<T> {
    fn locked(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> Locked<T> for Mutex<T> {
    fn locked(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// At most this many browsers are open on a computer.
const MOST_OPEN: usize = 3;
/// How long a browser stays open when nobody looks at it.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// How long Chrome has to answer one command. `FLEETOS_BROWSER_ANSWER_MS` is for tests.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);
/// How long an address may take to start answering before the person is told it is slow.
const SLOW_AFTER: Duration = Duration::from_secs(8);
/// How long Chrome has to close by itself before it is stopped.
const CLOSE_WITHIN: Duration = Duration::from_secs(3);
/// A command of the page is small.
const MOST_COMMAND: usize = 64 * 1024;
/// What a part keeps of its HTML and its text.
const MOST_HTML: usize = 2000;
const MOST_TEXT: usize = 1000;
/// The size of the view, and what a page may ask for.
const SIZE: (u32, u32) = (1024, 768);
const SMALLEST: u32 = 200;
const LARGEST: u32 = 2400;
/// The most a picture of a part is wide and high, in pixels.
const MOST_PICTURE: f64 = 1600.0;

/// Frame kinds to the page (`WHY` is owner::WHY).
const PICTURE: u8 = 0;
const TEXT: u8 = 1;

/// The browsers open on this computer, by agent.
#[derive(Default)]
pub(super) struct Browsers {
    open: Mutex<HashMap<String, Arc<Session>>>,
    /// Held while one starts, so that two pages opening one agent's browser share it, and the
    /// count of open ones cannot be passed.
    starting: tokio::sync::Mutex<()>,
}

/// What a `browser` request is joined to.
pub(super) enum Joined {
    Here(Arc<Session>),
    /// The browser of an agent on a joined computer.
    There(Open),
}

#[derive(Deserialize)]
struct OpenParams {
    agent: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    /// A joined computer, when the agent is on one.
    #[serde(default)]
    host: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// Addresses

/// Whether `url` may be opened: `http` and `https` only.
pub(super) fn allowed(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) && rest.starts_with("//")
}

/// What a person typed as the address, as an address to open, or why it is not one. An address
/// with no scheme is a site: `http` for this computer and for numbers, `https` for the rest.
pub(super) fn address(typed: &str) -> Result<String, String> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Err("Type an address to open.".into());
    }
    if typed.chars().any(char::is_control) {
        return Err("That address has characters an address has none of.".into());
    }
    let shown = || {
        let head: String = typed.chars().take(60).collect();
        format!("{head} is not an address this browser opens. It opens http and https addresses only.")
    };
    if typed.contains("://") {
        return if allowed(typed) { Ok(typed.to_owned()) } else { Err(shown()) };
    }
    // `localhost:3000` looks like a scheme and a path: it is a host and a port.
    let host = typed.split(['/', '?', '#']).next().unwrap_or("");
    let port = |p: &str| (1..=5).contains(&p.len()) && p.chars().all(|c| c.is_ascii_digit());
    let (name, good) = if host.starts_with('[') {
        match host.rfind(']') {
            Some(i) => (&host[..=i], host[i + 1..].is_empty() || host[i + 1..].strip_prefix(':').is_some_and(port)),
            None => (host, false),
        }
    } else {
        match host.rsplit_once(':') {
            Some((n, p)) => (n, port(p)),
            None => (host, true),
        }
    };
    let plain = name.starts_with('[') || (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')));
    if !good || !plain {
        return Err(shown());
    }
    let near = name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".local")
        || name.starts_with('[')
        || name.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    Ok(format!("{}://{typed}", if near { "http" } else { "https" }))
}

// ---------------------------------------------------------------------------------------------
// Finding Chrome

/// Chrome, Chromium or Edge on this computer: `FLEETOS_CHROME` when it is set (and then only
/// it: a wrong path is no browser, not another one), else where each is installed on a Mac,
/// then its names on the `PATH`.
pub(super) fn find_chrome() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let path = std::env::var("PATH").unwrap_or_default();
    let apps = [PathBuf::from("/Applications"), home.join("Applications")];
    locate(std::env::var_os("FLEETOS_CHROME").map(PathBuf::from), &apps, &path)
}

fn locate(asked: Option<PathBuf>, apps: &[PathBuf], path: &str) -> Option<PathBuf> {
    const MAC: [&str; 3] = [
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "Chromium.app/Contents/MacOS/Chromium",
        "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ];
    const NAMES: [&str; 8] = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
        "microsoft-edge",
        "microsoft-edge-stable",
        "msedge",
    ];
    let is_file = |p: &PathBuf| p.is_file();
    if let Some(p) = asked {
        return Some(p).filter(is_file);
    }
    let mac = apps.iter().flat_map(|a| MAC.iter().map(move |m| a.join(m)));
    let named = path
        .split(':')
        .filter(|d| !d.is_empty())
        .flat_map(|d| NAMES.iter().map(move |n| Path::new(d).join(n)));
    mac.chain(named).find(is_file)
}

/// What the page says when there is none.
fn missing() -> RpcError {
    let how = if cfg!(target_os = "macos") {
        "On a Mac: brew install --cask google-chrome"
    } else {
        "On Debian or Ubuntu: sudo apt install chromium"
    };
    RpcError::app(
        "no_browser",
        format!("This computer has no Chrome, Chromium or Microsoft Edge, so it cannot open a browser for the agent. Install one, then open the browser again. {how}"),
    )
}

// ---------------------------------------------------------------------------------------------
// The profile

/// The folder of the profiles of browsers.
fn profiles(home: &Path) -> PathBuf {
    home.join("browser")
}

/// Delete the profiles a daemon that stopped left behind. No browser of this daemon is open yet.
pub(super) fn sweep(home: &Path) {
    let _ = std::fs::remove_dir_all(profiles(home));
}

/// Delete a profile. Chrome's helper processes may still be closing a file or two, so it is
/// tried again for a moment.
async fn remove_profile(dir: &Path) {
    for _ in 0..20 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    eprintln!("fleetosd: could not delete the browser profile {}", dir.display());
}

// ---------------------------------------------------------------------------------------------
// The DevTools protocol over a pipe

/// What is said to Chrome and heard back.
struct Cdp {
    out: mpsc::UnboundedSender<Vec<u8>>,
    next: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
}

impl Cdp {
    fn message(&self, session: Option<&str>, method: &str, params: Value) -> (u64, Vec<u8>) {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut m = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            m["sessionId"] = json!(s);
        }
        let mut bytes = m.to_string().into_bytes();
        bytes.push(0);
        (id, bytes)
    }

    /// Run a command and wait for its result.
    async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value, String> {
        self.call_within(session, method, params, answer()).await
    }

    async fn call_within(&self, session: Option<&str>, method: &str, params: Value, within: Duration) -> Result<Value, String> {
        let (id, bytes) = self.message(session, method, params);
        let (tx, rx) = oneshot::channel();
        self.waiting.locked().insert(id, tx);
        if self.out.send(bytes).is_err() {
            self.waiting.locked().remove(&id);
            return Err("The browser closed.".into());
        }
        match tokio::time::timeout(within, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("The browser closed.".into()),
            Err(_) => {
                self.waiting.locked().remove(&id);
                Err(format!("The browser did not answer {method}."))
            }
        }
    }

    /// Run a command whose result nobody needs. Commands keep the order they were given in.
    fn fire(&self, session: Option<&str>, method: &str, params: Value) {
        let (_, bytes) = self.message(session, method, params);
        let _ = self.out.send(bytes);
    }

    fn heard(&self, m: Value, events: &mpsc::UnboundedSender<Value>) {
        let Some(id) = m["id"].as_u64() else {
            let _ = events.send(m);
            return;
        };
        let Some(tx) = self.waiting.locked().remove(&id) else {
            return;
        };
        let _ = tx.send(match m.get("error") {
            Some(e) => Err(e["message"].as_str().unwrap_or("Chrome refused").to_owned()),
            None => Ok(m["result"].clone()),
        });
    }
}

/// Hear Chrome until it closes its end. Its events go to `events`.
async fn hear(mut from: ChildStdout, cdp: Arc<Cdp>, events: mpsc::UnboundedSender<Value>) {
    let mut message = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match from.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        // A message ends with a NUL byte; it can come in many chunks, or many in one.
        for part in chunk[..n].split_inclusive(|b| *b == 0) {
            message.extend_from_slice(part);
            if message.last() == Some(&0) {
                message.pop();
                if let Ok(m) = serde_json::from_slice::<Value>(&message) {
                    cdp.heard(m, &events);
                }
                message.clear();
            }
        }
    }
    // Whoever still waits for an answer learns that none comes.
    cdp.waiting.locked().clear();
}

/// Say to Chrome what `from` gets, each message ended with a NUL byte.
async fn say(mut to: ChildStdin, mut from: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(bytes) = from.recv().await {
        if to.write_all(&bytes).await.is_err() || to.flush().await.is_err() {
            return;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The process

/// The Chrome process this daemon started, and the way to stop it by its own process number.
struct Proc {
    stop: Mutex<Option<oneshot::Sender<()>>>,
    exited: watch::Receiver<bool>,
}

impl Proc {
    /// Start Chrome with the pipe as its descriptors 3 and 4, and no other way in. The shell only
    /// moves the descriptors: this crate does not use `unsafe` to do it itself.
    fn start(chrome: &Path, profile: &Path, size: (u32, u32)) -> std::io::Result<(Proc, ChildStdin, ChildStdout)> {
        let flags = [
            "--headless=new".to_owned(),
            "--remote-debugging-pipe".to_owned(),
            format!("--user-data-dir={}", profile.display()),
            format!("--window-size={},{}", size.0, size.1),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--disable-sync".into(),
            "--disable-extensions".into(),
            "--disable-default-apps".into(),
            "--disable-background-networking".into(),
            "--disable-component-update".into(),
            "--disable-breakpad".into(),
            "--disable-dev-shm-usage".into(),
            "--disable-features=Translate,MediaRouter,OptimizationHints".into(),
            "--password-store=basic".into(),
            "--use-mock-keychain".into(),
            "--mute-audio".into(),
            "about:blank".into(),
        ];
        let mut child = Command::new("sh")
            // 3 is what Chrome reads and 4 what it writes; 0 and 1 are then closed to it.
            .args(["-c", r#"exec "$@" 3<&0 4>&1 </dev/null >/dev/null"#, "sh"])
            .arg(chrome)
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(profile.join(SAID))?)
            .kill_on_drop(true)
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::Error::other("no pipe to the browser"));
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let (done, exited) = watch::channel(false);
        tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                _ = stopped => {
                    let _ = child.kill().await;
                }
            }
            let _ = done.send(true);
        });
        Ok((Proc { stop: Mutex::new(Some(stop)), exited }, stdin, stdout))
    }

    fn kill(&self) {
        if let Some(stop) = self.stop.locked().take() {
            let _ = stop.send(());
        }
    }

    /// Wait for it to end.
    async fn ended(&self) {
        let mut exited = self.exited.clone();
        let _ = exited.wait_for(|e| *e).await;
    }

    /// Whether it ended within `within`.
    async fn gone(&self, within: Duration) -> bool {
        tokio::time::timeout(within, self.ended()).await.is_ok()
    }
}

/// What Chrome writes while it starts, in its profile, which goes with it.
const SAID: &str = "fleetos-chrome.log";

/// The last thing Chrome called an error, without the process and the source line before it:
/// `[7:7:0101/21:00:00.1:ERROR:zygote_host_impl_linux.cc(101)] Running as root ...`.
fn reason(said: &str) -> Option<String> {
    let line = said.lines().rev().find(|l| l.contains("ERROR:") || l.contains("FATAL:"))?;
    let words = line.split_once("] ").map_or(line, |(_, words)| words).trim();
    (!words.is_empty()).then(|| words.chars().take(300).collect())
}

// ---------------------------------------------------------------------------------------------
// A browser

pub(super) struct Session {
    agent: String,
    cdp: Arc<Cdp>,
    proc: Proc,
    profile: PathBuf,
    /// The page's target, its protocol session and its main frame.
    target: String,
    sid: String,
    frame: String,
    size: Mutex<(u32, u32)>,
    /// The newest picture: a page that reads slowly gets this one, never the ones before.
    pictures: watch::Sender<Option<Arc<Vec<u8>>>>,
    /// The address and title.
    at: watch::Sender<(String, String)>,
    /// Things to tell every page looking: an address refused, a dialog closed.
    notes: broadcast::Sender<Value>,
    /// Why it closed, once it has.
    closed: watch::Sender<Option<String>>,
    viewers: AtomicUsize,
    /// Counts the times somebody joined, so that a timer of an earlier leaving knows it is old.
    epoch: AtomicU64,
    closing: AtomicBool,
}

impl Session {
    fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Start Chrome and open its one page.
    async fn start(agent: &str, chrome: &Path, profile: PathBuf, size: (u32, u32)) -> Result<Arc<Session>, String> {
        std::fs::create_dir_all(&profile).map_err(|e| format!("could not make the browser's folder: {e}"))?;
        let (proc, stdin, stdout) = match Proc::start(chrome, &profile, size) {
            Ok(started) => started,
            Err(e) => {
                remove_profile(&profile).await;
                return Err(format!("could not start {}: {e}", chrome.display()));
            }
        };
        let (out, to_chrome) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();
        let cdp = Arc::new(Cdp { out, next: AtomicU64::new(0), waiting: Mutex::default() });
        tokio::spawn(say(stdin, to_chrome));
        tokio::spawn(hear(stdout, cdp.clone(), events_tx));
        // The whole start has the time one command has: a Chrome that never answers is not waited for.
        let opened = match tokio::time::timeout(answer(), Self::open_page(&cdp, size)).await {
            Ok(r) => r,
            Err(_) => Err("The browser did not answer when it started.".to_owned()),
        };
        match opened {
            Ok((target, sid, frame)) => {
                let (pictures, _) = watch::channel(None);
                let (at, _) = watch::channel((String::new(), String::new()));
                let (notes, _) = broadcast::channel(16);
                let (closed, _) = watch::channel(None);
                let session = Arc::new(Session {
                    agent: agent.to_owned(),
                    cdp,
                    proc,
                    profile,
                    target,
                    sid,
                    frame,
                    size: Mutex::new(size),
                    pictures,
                    at,
                    notes,
                    closed,
                    viewers: AtomicUsize::new(0),
                    epoch: AtomicU64::new(0),
                    closing: AtomicBool::new(false),
                });
                tokio::spawn(session.clone().happenings(events));
                // If Chrome goes by itself, the browser goes with it.
                let watching = session.clone();
                tokio::spawn(async move {
                    watching.proc.ended().await;
                    watching.close("The browser stopped.").await;
                });
                session.restart_screencast();
                Ok(session)
            }
            Err(why) => {
                proc.kill();
                proc.gone(CLOSE_WITHIN).await;
                let said = std::fs::read_to_string(profile.join(SAID)).unwrap_or_default();
                remove_profile(&profile).await;
                Err(match reason(&said) {
                    Some(reason) => format!("{why} It said: {reason}"),
                    None => why,
                })
            }
        }
    }

    /// Attach to the page Chrome opened, and set it up: what it may do, and what it shows.
    async fn open_page(cdp: &Cdp, size: (u32, u32)) -> Result<(String, String, String), String> {
        let targets = cdp.call(None, "Target.getTargets", json!({})).await?;
        let target = match targets["targetInfos"]
            .as_array()
            .and_then(|all| all.iter().find(|t| t["type"] == "page"))
            .and_then(|t| t["targetId"].as_str())
        {
            Some(t) => t.to_owned(),
            None => cdp.call(None, "Target.createTarget", json!({ "url": "about:blank" })).await?["targetId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let sid = cdp.call(None, "Target.attachToTarget", json!({ "targetId": target, "flatten": true })).await?["sessionId"]
            .as_str()
            .ok_or("Chrome gave no session")?
            .to_owned();
        let s = Some(sid.as_str());
        // Downloads are refused, and pages opened by a page are found (see `happenings`).
        cdp.call(None, "Browser.setDownloadBehavior", json!({ "behavior": "deny" })).await?;
        cdp.call(None, "Target.setDiscoverTargets", json!({ "discover": true })).await?;
        cdp.call(s, "Page.enable", json!({})).await?;
        cdp.call(s, "DOM.enable", json!({})).await?;
        // Each page that is loaded as a document is checked before it is fetched, also after a
        // redirect.
        cdp.call(s, "Fetch.enable", json!({ "patterns": [{ "urlPattern": "*", "resourceType": "Document", "requestStage": "Request" }] })).await?;
        cdp.call(s, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true })).await?;
        set_size(cdp, s, size).await?;
        if let Ok(v) = cdp.call(None, "Browser.getVersion", json!({})).await
            && let Some(ua) = v["userAgent"].as_str()
        {
            let _ = cdp.call(s, "Emulation.setUserAgentOverride", json!({ "userAgent": ua.replace("HeadlessChrome", "Chrome") })).await;
        }
        // The page tells its title when it changes: Chrome's own event for it is not reliable.
        cdp.call(s, "Runtime.enable", json!({})).await?;
        cdp.call(s, "Runtime.addBinding", json!({ "name": "fleetosTitle" })).await?;
        cdp.call(s, "Page.addScriptToEvaluateOnNewDocument", json!({ "source": SAME_VIEW })).await?;
        let tree = cdp.call(s, "Page.getFrameTree", json!({})).await?;
        let frame = tree["frameTree"]["frame"]["id"].as_str().ok_or("Chrome gave no frame")?.to_owned();
        Ok((target, sid, frame))
    }

    fn restart_screencast(&self) {
        let (w, h) = *self.size.locked();
        let s = Some(self.sid.as_str());
        self.cdp.fire(s, "Page.stopScreencast", json!({}));
        self.cdp.fire(
            s,
            "Page.startScreencast",
            json!({ "format": "jpeg", "quality": 70, "maxWidth": w, "maxHeight": h, "everyNthFrame": 1 }),
        );
    }

    fn note(&self, what: Value) {
        let _ = self.notes.send(what);
    }

    /// What Chrome tells: pictures, new addresses, dialogs, pages that a page opened.
    async fn happenings(self: Arc<Self>, mut events: mpsc::UnboundedReceiver<Value>) {
        let s = Some(self.sid.as_str());
        // Pages a page opened, which are not shown: they are closed when their address is known.
        let mut opened: HashSet<String> = HashSet::new();
        while let Some(e) = events.recv().await {
            let p = &e["params"];
            match e["method"].as_str().unwrap_or("") {
                "Page.screencastFrame" => {
                    if let Some(picture) = p["data"].as_str().and_then(|d| base64::engine::general_purpose::STANDARD.decode(d).ok()) {
                        self.pictures.send_replace(Some(Arc::new(picture)));
                    }
                    // Chrome sends the next one after this is answered.
                    self.cdp.fire(s, "Page.screencastFrameAck", json!({ "sessionId": p["sessionId"] }));
                }
                "Page.javascriptDialogOpening" => {
                    // A page must never hang on one. An alert is read and closed, a leaving page
                    // may go, and a question is answered no.
                    let kind = p["type"].as_str().unwrap_or("");
                    let accept = matches!(kind, "alert" | "beforeunload");
                    self.cdp.fire(s, "Page.handleJavaScriptDialog", json!({ "accept": accept }));
                    if kind != "beforeunload" {
                        let said: String = p["message"].as_str().unwrap_or("").chars().take(200).collect();
                        self.note(json!({ "note": format!("The website showed a message: {said}") }));
                    }
                }
                "Page.frameNavigated" if p["frame"]["parentId"].is_null() => {
                    let url = p["frame"]["url"].as_str().unwrap_or("");
                    if !(allowed(url) || url == "about:blank" || url.starts_with("chrome-error://")) {
                        self.cdp.fire(s, "Page.navigate", json!({ "url": "about:blank" }));
                        self.note(json!({ "error": format!("{} is not an address this browser opens. It opens http and https addresses only.", head(url, 60)) }));
                    }
                }
                "Fetch.requestPaused" => {
                    let id = p["requestId"].clone();
                    if allowed(p["request"]["url"].as_str().unwrap_or("")) {
                        self.cdp.fire(s, "Fetch.continueRequest", json!({ "requestId": id }));
                    } else {
                        self.cdp.fire(s, "Fetch.failRequest", json!({ "requestId": id, "errorReason": "BlockedByClient" }));
                        let url = p["request"]["url"].as_str().unwrap_or("");
                        self.note(json!({ "error": format!("{} is not an address this browser opens. It opens http and https addresses only.", head(url, 60)) }));
                    }
                }
                "Target.targetCreated" | "Target.targetInfoChanged" => {
                    let info = &p["targetInfo"];
                    let id = info["targetId"].as_str().unwrap_or("");
                    let url = info["url"].as_str().unwrap_or("");
                    if id == self.target {
                        let said = info["title"].as_str().unwrap_or("");
                        self.at.send_if_modified(|was| {
                            // A new address starts with its own title; the same one keeps the
                            // title the page has told (SAME_VIEW tells it).
                            let title = if was.0 != url { if said.is_empty() { url } else { said } } else if said.is_empty() { &was.1 } else { said };
                            let now = (url.to_owned(), title.to_owned());
                            std::mem::replace(was, now.clone()) != now
                        });
                    } else if info["type"] == "page" {
                        // A new window opens in this view instead.
                        if e["method"] == "Target.targetCreated" {
                            opened.insert(id.to_owned());
                        }
                        if opened.contains(id) && !url.is_empty() && url != "about:blank" {
                            opened.remove(id);
                            self.cdp.fire(None, "Target.closeTarget", json!({ "targetId": id }));
                            if allowed(url) {
                                self.cdp.fire(s, "Page.navigate", json!({ "url": url }));
                            }
                        }
                    }
                }
                "Runtime.bindingCalled" if p["name"] == "fleetosTitle" => {
                    let title = head(p["payload"].as_str().unwrap_or(""), 300);
                    self.at.send_if_modified(|was| !title.is_empty() && std::mem::replace(&mut was.1, title.clone()) != title);
                }
                "Target.targetDestroyed" => {
                    opened.remove(p["targetId"].as_str().unwrap_or(""));
                }
                "Inspector.targetCrashed" => {
                    self.close("The page crashed.").await;
                }
                _ => {}
            }
        }
    }

    // --- what a person does -----------------------------------------------------------------

    /// One command of the page. The ones that take a while run on their own, so that keys and
    /// the pointer are never held up behind them.
    fn command(self: &Arc<Self>, msg: Value, reply: &mpsc::Sender<Value>) {
        let s = Some(self.sid.as_str());
        if let Some(url) = msg["go"].as_str() {
            let (me, reply, url) = (self.clone(), reply.clone(), url.to_owned());
            tokio::spawn(async move {
                let said = match address(&url) {
                    Ok(url) => me.go(&url).await,
                    Err(why) => Some(why),
                };
                if let Some(why) = said {
                    let _ = reply.send(json!({ "error": why })).await;
                }
            });
        } else if let Some(nav) = msg["nav"].as_str() {
            let (me, nav) = (self.clone(), nav.to_owned());
            tokio::spawn(async move { me.nav(&nav).await });
        } else if let Some(m) = msg.get("mouse") {
            if let Some(event) = mouse_event(m) {
                self.cdp.fire(s, "Input.dispatchMouseEvent", event);
            }
        } else if let Some(k) = msg.get("key") {
            for event in key_events(k) {
                self.cdp.fire(s, "Input.dispatchKeyEvent", event);
            }
        } else if let Some(size) = msg["size"].as_array() {
            let wide = size.first().and_then(Value::as_f64).unwrap_or(0.0) as u32;
            let high = size.get(1).and_then(Value::as_f64).unwrap_or(0.0) as u32;
            let (me, reply) = (self.clone(), reply.clone());
            tokio::spawn(async move {
                if let Err(why) = me.resize((wide, high)).await {
                    let _ = reply.send(json!({ "error": why })).await;
                }
            });
        } else if let Some(at) = msg["point"].as_array() {
            let x = at.first().and_then(Value::as_f64).unwrap_or(-1.0);
            let y = at.get(1).and_then(Value::as_f64).unwrap_or(-1.0);
            let take = msg["take"].as_bool().unwrap_or(false);
            let (me, reply) = (self.clone(), reply.clone());
            tokio::spawn(async move {
                let said = match me.point(x, y, take).await {
                    Ok(part) => json!({ "part": part, "take": take }),
                    Err(why) => json!({ "error": why, "take": take }),
                };
                let _ = reply.send(said).await;
            });
        }
    }

    /// Open an address that `address` has passed. `None` when it loaded, else what to tell.
    async fn go(&self, url: &str) -> Option<String> {
        // Chrome answers when the address has started to answer. One that does not is still
        // tried: the person is told, and can type another address, which replaces it.
        match self.cdp.call_within(Some(&self.sid), "Page.navigate", json!({ "url": url }), SLOW_AFTER).await {
            Ok(r) => r["errorText"].as_str().map(|e| format!("{} did not open: {}.", head(url, 80), plain_error(e))),
            Err(why) if why.contains("did not answer") => Some(format!("{} is slow to answer. The browser keeps trying: type another address to stop it.", head(url, 80))),
            Err(why) => Some(why),
        }
    }

    async fn nav(&self, nav: &str) {
        let s = Some(self.sid.as_str());
        if nav == "again" {
            self.cdp.fire(s, "Page.reload", json!({}));
            return;
        }
        let Ok(h) = self.cdp.call(s, "Page.getNavigationHistory", json!({})).await else {
            return;
        };
        let here = h["currentIndex"].as_i64().unwrap_or(0);
        let there = if nav == "back" { here - 1 } else { here + 1 };
        if let Some(entry) = usize::try_from(there).ok().and_then(|i| h["entries"].get(i)) {
            self.cdp.fire(s, "Page.navigateToHistoryEntry", json!({ "entryId": entry["id"] }));
        }
    }

    async fn resize(&self, (w, h): (u32, u32)) -> Result<(), String> {
        let size = (w.clamp(SMALLEST, LARGEST), h.clamp(SMALLEST, LARGEST));
        if std::mem::replace(&mut *self.size.locked(), size) == size {
            return Ok(());
        }
        set_size(&self.cdp, Some(&self.sid), size).await?;
        self.restart_screencast();
        Ok(())
    }

    /// What is at `(x, y)` of the picture: its selector, HTML, text, size and styles, and with
    /// `take` its picture. Asked in a world of its own, so that the website's scripts see and
    /// change nothing of it.
    async fn point(&self, x: f64, y: f64, take: bool) -> Result<Value, String> {
        let s = Some(self.sid.as_str());
        let (wide, high) = *self.size.locked();
        if !(x >= 0.0 && y >= 0.0 && x < f64::from(wide) && y < f64::from(high)) {
            return Err("That is outside the page.".into());
        }
        // Chrome finds the node by its place in the page, which may be scrolled.
        let m = self.cdp.call(s, "Page.getLayoutMetrics", json!({})).await?;
        let (px, py) = (m["cssVisualViewport"]["pageX"].as_f64().unwrap_or(0.0), m["cssVisualViewport"]["pageY"].as_f64().unwrap_or(0.0));
        let hit = self.cdp.call(s, "DOM.getNodeForLocation", json!({ "x": (x + px) as i64, "y": (y + py) as i64, "includeUserAgentShadowDOM": false })).await?;
        let frame = hit["frameId"].as_str().unwrap_or(&self.frame);
        let world = self.cdp.call(s, "Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": "fleetos" })).await?;
        let node = self.cdp.call(s, "DOM.resolveNode", json!({ "backendNodeId": hit["backendNodeId"], "executionContextId": world["executionContextId"] })).await?;
        // The element: a text is pointed at through the one it is in.
        let element = self
            .cdp
            .call(s, "Runtime.callFunctionOn", json!({ "objectId": node["object"]["objectId"], "functionDeclaration": "function() { return this.nodeType === 1 ? this : this.parentElement; }" }))
            .await?;
        let object = element["result"]["objectId"].as_str().ok_or("There is nothing to point at there.")?;
        let backend = self.cdp.call(s, "DOM.describeNode", json!({ "objectId": object })).await?["node"]["backendNodeId"].clone();
        let quads = self.cdp.call(s, "DOM.getContentQuads", json!({ "backendNodeId": backend })).await?;
        let box_ = bounds(&quads["quads"]).ok_or("That part of the page has no size.")?;
        let seen = self
            .cdp
            .call(s, "Runtime.callFunctionOn", json!({ "objectId": object, "functionDeclaration": INSPECT, "returnByValue": true }))
            .await?;
        let mut part = seen["result"]["value"].clone();
        if !part.is_object() {
            return Err("That part of the page could not be read.".into());
        }
        part["box"] = json!(box_);
        part["source"] = json!("website");
        if let Some(t) = part["html"].as_str() {
            part["html"] = json!(head(t, MOST_HTML));
        }
        if let Some(t) = part["text"].as_str() {
            part["text"] = json!(head(t, MOST_TEXT));
        }
        if !take {
            // Only what the box on the page needs.
            return Ok(json!({ "selector": part["selector"], "tag": part["tag"], "box": box_ }));
        }
        part["picture"] = json!(self.picture_of(box_).await?);
        Ok(part)
    }

    /// A JPEG of the box `[x, y, w, h]` of the view, as base64.
    async fn picture_of(&self, [x, y, w, h]: [f64; 4]) -> Result<String, String> {
        let s = Some(self.sid.as_str());
        // The box is in the view. The clip is in the page, which may be scrolled.
        let m = self.cdp.call(s, "Page.getLayoutMetrics", json!({})).await?;
        let (ox, oy) = (m["cssVisualViewport"]["pageX"].as_f64().unwrap_or(0.0), m["cssVisualViewport"]["pageY"].as_f64().unwrap_or(0.0));
        let clip = json!({ "x": x + ox, "y": y + oy, "width": w.min(MOST_PICTURE), "height": h.min(MOST_PICTURE), "scale": 1 });
        let shot = self.cdp.call(s, "Page.captureScreenshot", json!({ "format": "jpeg", "quality": 80, "clip": clip, "captureBeyondViewport": true })).await;
        // A picture of a clip changes the view for a moment: put it back as it was, or the
        // pictures of the page that follow are that part, blown up.
        let size = *self.size.locked();
        let _ = set_size(&self.cdp, s, size).await;
        self.restart_screencast();
        let shot = shot?;
        shot["data"].as_str().map(str::to_owned).ok_or_else(|| "Chrome gave no picture.".into())
    }

    // --- closing ----------------------------------------------------------------------------

    /// Close the browser: Chrome first by itself, else stopped by its process number, then its
    /// profile deleted. Only once, and the pages looking are told why.
    pub(super) async fn close(&self, why: &str) {
        if self.closing.swap(true, Ordering::SeqCst) {
            return;
        }
        self.closed.send_replace(Some(why.to_owned()));
        self.cdp.fire(None, "Browser.close", json!({}));
        if !self.proc.gone(CLOSE_WITHIN).await {
            self.proc.kill();
            self.proc.gone(CLOSE_WITHIN).await;
        }
        remove_profile(&self.profile).await;
    }

    /// Somebody looks at it. When the last one stops, it closes after a while.
    fn join(self: &Arc<Self>) -> Viewer {
        self.viewers.fetch_add(1, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        Viewer(self.clone())
    }

    /// Serve one page looking at this browser, until it goes away or the browser closes.
    pub(super) async fn serve(
        self: &Arc<Self>,
        mut read: impl AsyncRead + Unpin,
        mut write: impl AsyncWrite + Unpin + Send + 'static,
    ) -> std::io::Result<()> {
        let _looking = self.join();
        let (reply, mut replies) = mpsc::channel::<Value>(16);
        let mut pictures = self.pictures.subscribe();
        let mut at = self.at.subscribe();
        let mut notes = self.notes.subscribe();
        let mut closed = self.closed.subscribe();
        // What is there now, for a page that comes to a browser that is open already.
        let first = pictures.borrow_and_update().clone();
        let there = at.borrow_and_update().clone();
        if first.is_none() {
            self.restart_screencast();
        }
        let mut out = tokio::spawn(async move {
            async fn text(write: &mut (impl AsyncWrite + Unpin), v: &Value) -> std::io::Result<()> {
                write.write_all(&frame(TEXT, v.to_string().as_bytes())).await
            }
            if let Some(p) = first
                && write.write_all(&frame(PICTURE, &p)).await.is_err()
            {
                return;
            }
            if !there.0.is_empty() && text(&mut write, &json!({ "at": there.0, "title": there.1 })).await.is_err() {
                return;
            }
            loop {
                let sent = tokio::select! {
                    // The newest only: pictures that came while this one was written are gone.
                    Ok(()) = pictures.changed() => {
                        let p = pictures.borrow_and_update().clone();
                        match p {
                            Some(p) => write.write_all(&frame(PICTURE, &p)).await,
                            None => Ok(()),
                        }
                    }
                    Ok(()) = at.changed() => {
                        let (url, title) = at.borrow_and_update().clone();
                        text(&mut write, &json!({ "at": url, "title": title })).await
                    }
                    got = notes.recv() => match got {
                        Ok(n) => text(&mut write, &n).await,
                        Err(broadcast::error::RecvError::Lagged(_)) => Ok(()),
                        Err(_) => return,
                    },
                    Some(r) = replies.recv() => text(&mut write, &r).await,
                    Ok(()) = closed.changed() => {
                        let why = closed.borrow().clone().unwrap_or_default();
                        let _ = text(&mut write, &json!({ "error": why, "closed": true })).await;
                        return;
                    }
                    else => return,
                };
                if sent.is_err() {
                    return;
                }
            }
        });
        let mut head = [0u8; 5];
        loop {
            tokio::select! {
                got = read.read_exact(&mut head) => {
                    if got.is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
                    if len > MOST_COMMAND {
                        break;
                    }
                    let mut data = vec![0u8; len];
                    if read.read_exact(&mut data).await.is_err() {
                        break;
                    }
                    if head[0] == TEXT
                        && let Ok(msg) = serde_json::from_slice::<Value>(&data)
                    {
                        self.command(msg, &reply);
                    }
                }
                // The browser closed, or the page went away.
                _ = &mut out => break,
            }
        }
        out.abort();
        Ok(())
    }
}

/// A page looking at a browser. When the last one goes, the browser closes after a while.
struct Viewer(Arc<Session>);

impl Drop for Viewer {
    fn drop(&mut self) {
        let s = self.0.clone();
        if s.viewers.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        let epoch = s.epoch.load(Ordering::SeqCst);
        tokio::spawn(async move {
            tokio::time::sleep(idle()).await;
            if s.viewers.load(Ordering::SeqCst) == 0 && s.epoch.load(Ordering::SeqCst) == epoch {
                s.close("Nobody looked at the browser for 10 minutes, so it closed.").await;
            }
        });
    }
}

/// How long Chrome has to answer a command.
fn answer() -> Duration {
    std::env::var("FLEETOS_BROWSER_ANSWER_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(ANSWER_WITHIN, Duration::from_millis)
}

/// How long nobody looks before it closes. `FLEETOS_BROWSER_IDLE_MS` is for tests.
fn idle() -> Duration {
    std::env::var("FLEETOS_BROWSER_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(IDLE, Duration::from_millis)
}

// ---------------------------------------------------------------------------------------------
// The daemon

impl Daemon {
    /// Whether `agent` is there: a worker that has not exited, or a session that is connected.
    fn agent_is_here(&self, agent: &str) -> bool {
        self.is_live_worker(agent) || self.store().endpoint(agent).ok().flatten().is_some_and(|e| e.live)
    }

    /// Open, or join, the browser of `agent`.
    async fn browser_of(self: &Arc<Self>, agent: &str, size: (u32, u32)) -> Result<Arc<Session>, RpcError> {
        if !self.agent_is_here(agent) {
            return Err(RpcError::app("unknown_agent", format!("{agent} is not running on this computer, so it has no browser.")));
        }
        let _one_at_a_time = self.browsers.starting.lock().await;
        let mine = {
            let mut open = self.browsers.open.locked();
            open.retain(|_, s| !s.is_closing());
            if let Some(s) = open.get(agent) {
                return Ok(s.clone());
            }
            if open.len() >= MOST_OPEN {
                return Err(RpcError::app(
                    "too_many_browsers",
                    format!("{MOST_OPEN} browsers are open on this computer. Close the one of another agent first: it closes when nobody looks at it for 10 minutes."),
                ));
            }
            profiles(&self.home).join(uuid::Uuid::now_v7().to_string())
        };
        let chrome = find_chrome().ok_or_else(missing)?;
        let size = (size.0.clamp(SMALLEST, LARGEST), size.1.clamp(SMALLEST, LARGEST));
        let session = Session::start(agent, &chrome, mine, size)
            .await
            .map_err(|why| RpcError::app("browser_failed", format!("The browser could not start: {why}")))?;
        self.browsers.open.locked().insert(agent.to_owned(), session.clone());
        // It goes with the agent.
        let (d, s) = (self.clone(), session.clone());
        tokio::spawn(async move {
            let mut closed = s.closed.subscribe();
            loop {
                let changed = d.notify.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !d.agent_is_here(&s.agent) {
                    s.close("The agent ended, so its browser closed.").await;
                    return;
                }
                tokio::select! {
                    () = &mut changed => {}
                    _ = closed.wait_for(Option::is_some) => return,
                }
            }
        });
        Ok(session)
    }

    /// Check a `browser` request and join what it names: the browser here, or the one on the
    /// joined computer `host`. Who may was checked with the caller's process (identity.rs).
    pub(super) async fn browser_join(self: &Arc<Self>, params: Value) -> Result<Joined, RpcError> {
        if let Some(who) = params["as"].as_str() {
            owner::human_only(who)?;
        }
        let p: OpenParams = super::params(params)?;
        if p.host.as_deref().is_some_and(|h| !h.is_empty()) {
            let want = json!({ "op": "browser", "agent": p.agent, "width": p.width, "height": p.height });
            return Ok(Joined::There(self.open_on(p.host.as_deref().unwrap_or(""), &want).await?));
        }
        let size = (p.width.unwrap_or(SIZE.0), p.height.unwrap_or(SIZE.1));
        Ok(Joined::Here(self.browser_of(&p.agent, size).await?))
    }

    /// Carry a joined connection until either side ends it.
    pub(super) async fn browser_carry(
        self: &Arc<Self>,
        joined: Joined,
        read: impl AsyncRead + Unpin,
        write: impl AsyncWrite + Unpin + Send + 'static,
    ) -> std::io::Result<()> {
        match joined {
            Joined::Here(session) => session.serve(read, write).await,
            Joined::There(stream) => owner::relay(stream, read, write).await,
        }
    }

    /// The owner signed in at `from` opens the browser of an agent here.
    pub(super) async fn on_browser(self: &Arc<Self>, from: &str, conn: &Connection, req: Value, stream: Open) {
        let Open { mut send, recv } = stream;
        let got = match self.owner_may(from, conn) {
            Ok(()) => {
                let want = json!({ "agent": req["agent"], "width": req["width"], "height": req["height"] });
                self.browser_join(want).await
            }
            Err(e) => Err(e),
        };
        let answer = got.as_ref().map_or_else(super::mesh::refusal, |_| json!({ "ok": true }));
        if send.write_all(format!("{answer}\n").as_bytes()).await.is_err() {
            return;
        }
        if let Ok(joined) = got {
            let _ = self.browser_carry(joined, recv, send).await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Small things

/// A frame: its kind, the length of its data, its data.
fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + data.len());
    f.push(kind);
    f.extend((data.len() as u32).to_be_bytes());
    f.extend_from_slice(data);
    f
}

/// The first `n` characters of `s`.
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// What Chrome says when a page does not load, in words.
fn plain_error(e: &str) -> String {
    let e = e.strip_prefix("net::ERR_").unwrap_or(e);
    match e {
        "CONNECTION_REFUSED" => "nothing answers there".into(),
        "NAME_NOT_RESOLVED" => "the name was not found".into(),
        "CONNECTION_TIMED_OUT" | "TIMED_OUT" => "it did not answer in time".into(),
        "BLOCKED_BY_CLIENT" => "it is not an http or https address".into(),
        other => other.replace('_', " ").to_lowercase(),
    }
}

async fn set_size(cdp: &Cdp, s: Option<&str>, (w, h): (u32, u32)) -> Result<(), String> {
    cdp.call(s, "Emulation.setDeviceMetricsOverride", json!({ "width": w, "height": h, "deviceScaleFactor": 1, "mobile": false })).await?;
    Ok(())
}

/// The rectangle `[x, y, w, h]` that holds all the quads (`DOM.getContentQuads`).
fn bounds(quads: &Value) -> Option<[f64; 4]> {
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for q in quads.as_array()? {
        for pair in q.as_array()?.chunks(2) {
            let (x, y) = (pair.first()?.as_f64()?, pair.get(1)?.as_f64()?);
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
    }
    let (w, h) = ((x1 - x0).round(), (y1 - y0).round());
    (x1 >= x0 && w >= 1.0 && h >= 1.0).then_some([x0.round(), y0.round(), w, h])
}

/// `{mouse: {kind, x, y, button, dx, dy}}` as Chrome's mouse event.
fn mouse_event(m: &Value) -> Option<Value> {
    let kind = match m["kind"].as_str()? {
        "down" => "mousePressed",
        "up" => "mouseReleased",
        "move" => "mouseMoved",
        "wheel" => "mouseWheel",
        _ => return None,
    };
    let (x, y) = (m["x"].as_f64()?, m["y"].as_f64()?);
    if !(x.is_finite() && y.is_finite()) {
        return None;
    }
    let (button, bit) = match m["button"].as_str().unwrap_or("left") {
        "middle" => ("middle", 4),
        "right" => ("right", 2),
        "none" => ("none", 0),
        _ => ("left", 1),
    };
    let held = m["buttons"].as_u64().unwrap_or(if kind == "mousePressed" { bit } else { 0 });
    Some(json!({
        "type": kind,
        "x": x,
        "y": y,
        "button": if kind == "mouseMoved" && held == 0 { "none" } else { button },
        "buttons": held,
        "clickCount": if matches!(kind, "mousePressed" | "mouseReleased") { m["count"].as_u64().unwrap_or(1).clamp(1, 3) } else { 0 },
        "deltaX": m["dx"].as_f64().unwrap_or(0.0),
        "deltaY": m["dy"].as_f64().unwrap_or(0.0),
        "modifiers": m["mods"].as_u64().unwrap_or(0) & 15,
    }))
}

/// `{key: {kind, key, code, text}}` as Chrome's key events. A key with text is typed by one
/// event; a key without is a raw one (Enter makes its own text, for a form).
fn key_events(k: &Value) -> Vec<Value> {
    let key = k["key"].as_str().unwrap_or("");
    let code = k["code"].as_str().unwrap_or("");
    let mods = k["mods"].as_u64().unwrap_or(0) & 15;
    let mut text = k["text"].as_str().unwrap_or("").to_owned();
    if key == "Enter" && text.is_empty() {
        text = "\r".into();
    }
    // A shortcut is not typed text.
    if mods & 6 != 0 {
        text.clear();
    }
    let base = json!({ "key": key, "code": code, "modifiers": mods, "windowsVirtualKeyCode": virtual_key(key, code), "nativeVirtualKeyCode": virtual_key(key, code) });
    let with = |kind: &str, text: Option<&str>| {
        let mut e = base.clone();
        e["type"] = json!(kind);
        if let Some(t) = text {
            e["text"] = json!(t);
            e["unmodifiedText"] = json!(t);
        }
        e
    };
    match k["kind"].as_str().unwrap_or("") {
        "down" if text.is_empty() => {
            let mut e = with("rawKeyDown", None);
            // A Mac does not edit from a raw key: it is told which edit.
            let edit = match (mods & 6 != 0, key.to_lowercase().as_str()) {
                (true, "a") => Some("selectAll"),
                (true, "c") => Some("copy"),
                (true, "x") => Some("cut"),
                (true, "z") if mods & 8 == 0 => Some("undo"),
                (true, "z") => Some("redo"),
                _ => None,
            };
            if let Some(edit) = edit {
                e["commands"] = json!([edit]);
            }
            vec![e]
        }
        "down" => vec![with("keyDown", Some(&text))],
        "up" => vec![with("keyUp", None)],
        _ => Vec::new(),
    }
}

/// The number Windows gives a key, which Chrome wants for keys that edit or move.
fn virtual_key(key: &str, code: &str) -> u32 {
    match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Shift" => 16,
        "Control" => 17,
        "Alt" => 18,
        "Escape" => 27,
        " " => 32,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Delete" => 46,
        _ => {
            let c = code.strip_prefix("Key").or_else(|| code.strip_prefix("Digit")).unwrap_or(key);
            match c.chars().next() {
                Some(ch) if c.chars().count() == 1 && ch.is_ascii_alphanumeric() => u32::from(ch.to_ascii_uppercase()),
                _ => 0,
            }
        }
    }
}

/// Run in every page before its own scripts: a window it opens, and a link or a form that says
/// "new window", open in this view (specs/browser.md R-001).
const SAME_VIEW: &str = r#"(() => {
  window.open = (url) => { if (url) { location.assign(new URL(String(url), location.href).href); } return null; };
  const same = (e) => {
    const t = e.target && e.target.closest ? e.target.closest('a[target], form[target]') : null;
    if (t && t.target && t.target !== '_self') { t.target = '_self'; }
  };
  addEventListener('click', same, true);
  addEventListener('submit', same, true);
  addEventListener('auxclick', same, true);
  // Its title, told to the browser when it changes (SAME_VIEW).
  if (window === window.top) {
    let last = null;
    const tell = () => { if (document.title !== last && window.fleetosTitle) { last = document.title; window.fleetosTitle(last); } };
    new MutationObserver(tell).observe(document, { subtree: true, childList: true, characterData: true });
    addEventListener('DOMContentLoaded', tell);
    addEventListener('pageshow', tell);
  }
})()"#;

/// Run on the element that is pointed at, in the world of its own: what to tell the agent.
const INSPECT: &str = r#"function () {
  const el = this;
  const esc = (s) => (window.CSS && CSS.escape) ? CSS.escape(s) : String(s).replace(/[^a-zA-Z0-9_-]/g, '\\$&');
  const root = el.getRootNode();
  const scope = root && root.querySelectorAll ? root : document;
  const only = (sel) => {
    try { const all = scope.querySelectorAll(sel); return all.length === 1 && all[0] === el; } catch (e) { return false; }
  };
  const step = (n) => {
    let s = n.localName;
    const parent = n.parentElement;
    if (parent) {
      const same = Array.from(parent.children).filter((c) => c.localName === n.localName);
      if (same.length > 1) { s += ':nth-of-type(' + (same.indexOf(n) + 1) + ')'; }
    }
    return s;
  };
  const selector = () => {
    if (el.id) { const s = '#' + esc(el.id); if (only(s)) { return s; } }
    const classes = Array.from(el.classList).slice(0, 3).map((c) => '.' + esc(c)).join('');
    if (classes && only(el.localName + classes)) { return el.localName + classes; }
    let sel = '';
    for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
      if (n !== el && n.id && scope.querySelectorAll('#' + esc(n.id)).length === 1) {
        sel = '#' + esc(n.id) + (sel ? ' > ' + sel : '');
        if (only(sel)) { return sel; }
        break;
      }
      sel = step(n) + (sel ? ' > ' + sel : '');
      if (only(sel)) { return sel; }
    }
    return sel;
  };
  const cs = getComputedStyle(el);
  const styles = {};
  for (const p of ['color', 'background-color', 'font-family', 'font-size', 'font-weight', 'line-height', 'display', 'position',
                   'margin', 'padding', 'border', 'border-radius', 'opacity']) {
    styles[p] = cs.getPropertyValue(p);
  }
  const r = el.getBoundingClientRect();
  return {
    selector: selector(),
    tag: el.localName,
    html: (el.outerHTML || '').slice(0, 2000),
    text: (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 1000),
    size: [Math.round(r.width), Math.round(r.height)],
    styles,
    url: location.href,
    title: document.title,
  };
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    // spec: browser.AC-003
    #[test]
    fn only_http_and_https_addresses_open() {
        for url in ["file:///etc/passwd", "chrome://settings", "about:blank", "javascript:alert(1)", "data:text/html,hi", "view-source:http://a.b", "ftp://a.b/x", "blob:http://a/b", "chrome-extension://x/y", "FILE:///etc/passwd", "\tfile:///etc/passwd", "http:/a.b", "httpx://a.b"] {
            assert!(address(url).is_err(), "{url} was let through");
        }
        for url in ["http://127.0.0.1:3000/a?b=c#d", "https://example.com", "HTTP://EXAMPLE.COM"] {
            assert_eq!(address(url).as_deref(), Ok(url), "{url}");
        }
    }

    #[test]
    fn an_address_without_a_scheme_is_a_site() {
        assert_eq!(address("localhost:3000").as_deref(), Ok("http://localhost:3000"));
        assert_eq!(address("  127.0.0.1:8080/x ").as_deref(), Ok("http://127.0.0.1:8080/x"));
        assert_eq!(address("app.localhost").as_deref(), Ok("http://app.localhost"));
        assert_eq!(address("[::1]:3000").as_deref(), Ok("http://[::1]:3000"));
        assert_eq!(address("example.com/path").as_deref(), Ok("https://example.com/path"));
        assert!(address("").is_err());
        assert!(address("two words").is_err());
        assert!(address("a\nb").is_err());
    }

    #[test]
    fn a_redirect_target_is_judged_as_an_address_is() {
        assert!(allowed("http://a.b/c"));
        assert!(allowed("HTTPS://a.b"));
        assert!(!allowed("file:///etc/passwd"));
        assert!(!allowed("chrome://version"));
        assert!(!allowed("about:blank"));
        assert!(!allowed("localhost:3000"));
        assert!(!allowed(""));
    }

    #[test]
    fn chrome_is_found_where_it_is_installed() {
        let dir = tempfile::tempdir().expect("dir");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let apps = [dir.path().join("Applications")];
        assert_eq!(locate(None, &apps, &bin.display().to_string()), None);
        std::fs::write(bin.join("chromium-browser"), "").expect("file");
        assert_eq!(locate(None, &apps, &bin.display().to_string()), Some(bin.join("chromium-browser")));
        // An installed app goes before a name on the path.
        let app = apps[0].join("Chromium.app/Contents/MacOS/Chromium");
        std::fs::create_dir_all(app.parent().expect("parent")).expect("app");
        std::fs::write(&app, "").expect("file");
        assert_eq!(locate(None, &apps, &bin.display().to_string()), Some(app));
        // Asked for by name, it wins.
        let mine = dir.path().join("mine");
        std::fs::write(&mine, "").expect("file");
        assert_eq!(locate(Some(mine.clone()), &apps, &bin.display().to_string()), Some(mine));
        // Not a file: not used.
        assert_eq!(locate(Some(dir.path().join("none")), &apps, ""), None);
    }

    // spec: browser.R-008
    #[test]
    fn a_computer_without_chrome_is_told_how_to_get_one() {
        let e = missing();
        assert!(e.message.contains("no Chrome, Chromium or Microsoft Edge"), "{}", e.message);
        assert!(e.message.contains("brew install") || e.message.contains("apt install"), "{}", e.message);
    }

    // spec: browser.AC-002
    #[test]
    fn an_old_profile_is_deleted_when_the_daemon_starts() {
        let home = tempfile::tempdir().expect("home");
        let old = profiles(home.path()).join("old");
        std::fs::create_dir_all(old.join("Default")).expect("profile");
        std::fs::write(old.join("Default").join("Cookies"), "x").expect("file");
        sweep(home.path());
        assert!(!old.exists() && !profiles(home.path()).exists());
        // Nothing there is not a failure.
        sweep(home.path());
    }

    #[test]
    fn the_browser_is_pointed_at_by_a_box_that_holds_all_its_lines() {
        let quads = json!([[10.0, 20.0, 50.0, 20.0, 50.0, 40.0, 10.0, 40.0], [10.0, 40.0, 30.0, 40.0, 30.0, 60.0, 10.0, 60.0]]);
        assert_eq!(bounds(&quads), Some([10.0, 20.0, 40.0, 40.0]));
        assert_eq!(bounds(&json!([])), None);
        assert_eq!(bounds(&json!([[1.0, 1.0, 1.2, 1.0, 1.2, 1.2, 1.0, 1.2]])), None);
    }

    #[test]
    fn mouse_and_keys_become_chromes_events() {
        let down = mouse_event(&json!({ "kind": "down", "x": 5, "y": 6, "button": "left" })).expect("down");
        assert_eq!((down["type"].as_str(), down["clickCount"].as_u64(), down["buttons"].as_u64()), (Some("mousePressed"), Some(1), Some(1)));
        let hover = mouse_event(&json!({ "kind": "move", "x": 5, "y": 6 })).expect("move");
        assert_eq!(hover["button"], "none");
        let wheel = mouse_event(&json!({ "kind": "wheel", "x": 1, "y": 1, "dy": 120 })).expect("wheel");
        assert_eq!(wheel["deltaY"], json!(120.0));
        assert!(mouse_event(&json!({ "kind": "down", "x": "a", "y": 1 })).is_none());
        assert!(mouse_event(&json!({ "kind": "poke", "x": 1, "y": 1 })).is_none());

        let a = key_events(&json!({ "kind": "down", "key": "a", "code": "KeyA", "text": "a" }));
        assert_eq!((a[0]["type"].as_str(), a[0]["text"].as_str(), a[0]["windowsVirtualKeyCode"].as_u64()), (Some("keyDown"), Some("a"), Some(65)));
        let enter = key_events(&json!({ "kind": "down", "key": "Enter", "code": "Enter" }));
        assert_eq!(enter[0]["text"], "\r");
        let back = key_events(&json!({ "kind": "down", "key": "Backspace", "code": "Backspace" }));
        assert_eq!((back[0]["type"].as_str(), back[0]["windowsVirtualKeyCode"].as_u64()), (Some("rawKeyDown"), Some(8)));
        let all = key_events(&json!({ "kind": "down", "key": "a", "code": "KeyA", "text": "a", "mods": 4 }));
        assert_eq!((all[0]["type"].as_str(), all[0]["commands"][0].as_str()), (Some("rawKeyDown"), Some("selectAll")));
        assert_eq!(key_events(&json!({ "kind": "up", "key": "a", "code": "KeyA" }))[0]["type"], "keyUp");
        assert!(key_events(&json!({ "kind": "sideways" })).is_empty());
    }

    #[tokio::test]
    async fn a_browser_that_does_not_start_says_why() {
        assert_eq!(reason("[1:1:0101/1.0:WARNING:a.cc(1)] slow\n"), None);
        let dir = tempfile::tempdir().expect("dir");
        let chrome = dir.path().join("chrome");
        std::fs::write(&chrome, "#!/bin/sh\necho '[7:7:0101/21:00:00.1:ERROR:zygote.cc(101)] Running as root is not supported.' >&2\nexit 1\n").expect("write");
        std::fs::set_permissions(&chrome, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("mode");
        let profile = dir.path().join("profile");
        let why = Session::start("claude.a.w1", &chrome, profile.clone(), SIZE).await.err().expect("it does not start");
        assert_eq!(why, "The browser closed. It said: Running as root is not supported.");
        assert!(!profile.exists());
    }

    #[test]
    fn frames_carry_their_length() {
        assert_eq!(frame(1, b"ab"), vec![1, 0, 0, 0, 2, b'a', b'b']);
    }
}
