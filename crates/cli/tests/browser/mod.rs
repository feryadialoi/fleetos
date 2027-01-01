//! A real headless Chrome, driven over the DevTools protocol, for tests that must see what a
//! browser does with a page. `None` when there is no Chrome on this computer: a test that wants
//! one says so and ends.
#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub struct Browser {
    child: Child,
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next: u64,
    session: String,
    _profile: tempfile::TempDir,
}

/// The Chrome to use: `FLEETOS_TEST_BROWSER`, or one of the usual places.
fn find() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FLEETOS_TEST_BROWSER") {
        return Some(PathBuf::from(p));
    }
    let known = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    if let Some(p) = known.iter().map(PathBuf::from).find(|p| p.exists()) {
        return Some(p);
    }
    let path = std::env::var_os("PATH")?;
    ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"]
        .iter()
        .flat_map(|n| std::env::split_paths(&path).map(move |d| d.join(n)))
        .find(|p| p.exists())
}

impl Browser {
    pub async fn start() -> Option<Browser> {
        let exe = find()?;
        let profile = tempfile::Builder::new().prefix("fb").tempdir_in("/tmp").ok()?;
        let mut child = Command::new(exe)
            .args(["--headless=new", "--no-first-run", "--no-default-browser-check", "--disable-gpu", "--no-sandbox"])
            .args(["--remote-debugging-port=0", "--window-size=1200,900", "about:blank"])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        let err = child.stderr.take()?;
        let url = tokio::task::spawn_blocking(move || {
            BufReader::new(err).lines().map_while(Result::ok).find_map(|l| l.split_once("DevTools listening on ").map(|(_, u)| u.trim().to_owned()))
        })
        .await
        .ok()??;
        let (ws, _) = tokio_tungstenite::connect_async(url).await.ok()?;
        let mut b = Browser { child, ws, next: 1, session: String::new(), _profile: profile };
        let target = b.send("Target.createTarget", json!({ "url": "about:blank" }), false).await["targetId"].as_str()?.to_owned();
        let attached = b.send("Target.attachToTarget", json!({ "targetId": target, "flatten": true }), false).await;
        b.session = attached["sessionId"].as_str()?.to_owned();
        b.send("Page.enable", json!({}), true).await;
        Some(b)
    }

    async fn send(&mut self, method: &str, params: Value, in_page: bool) -> Value {
        let id = self.next;
        self.next += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if in_page {
            msg["sessionId"] = json!(self.session);
        }
        self.ws.send(Message::text(msg.to_string())).await.expect("send to the browser");
        loop {
            let got = tokio::time::timeout(std::time::Duration::from_secs(30), self.ws.next())
                .await
                .unwrap_or_else(|_| panic!("the browser did not answer {method}"))
                .expect("the browser is there")
                .expect("a message");
            let Message::Text(text) = got else { continue };
            let v: Value = serde_json::from_str(&text).expect("json");
            if v["id"] == json!(id) {
                assert!(v.get("error").is_none(), "{method}: {v}");
                return v["result"].clone();
            }
        }
    }

    /// Go to `url` and wait until it has loaded.
    pub async fn go(&mut self, url: &str) {
        let at = self.send("Page.navigate", json!({ "url": url }), true).await;
        assert!(at.get("errorText").is_none(), "{url}: {at}");
        // Page.enable sends load events; wait for the document to be complete.
        for _ in 0..200 {
            if self.eval("document.readyState").await == json!("complete") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{url} did not load");
    }

    /// The value of the expression in the page; a promise is waited for.
    pub async fn eval(&mut self, expr: &str) -> Value {
        let r = self
            .send("Runtime.evaluate", json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }), true)
            .await;
        assert!(r.get("exceptionDetails").is_none(), "{expr}: {r}");
        r["result"]["value"].clone()
    }

    /// Evaluate `expr` until it is not false, null or empty.
    pub async fn until(&mut self, what: &str, expr: &str) -> Value {
        for _ in 0..200 {
            let v = self.eval(expr).await;
            if !matches!(v, Value::Null | Value::Bool(false)) && v != json!("") {
                return v;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{what} did not happen");
    }

    /// Make the window `width` by `height`, as a phone is.
    pub async fn size(&mut self, width: u32, height: u32) {
        let p = json!({ "width": width, "height": height, "deviceScaleFactor": 1, "mobile": false });
        self.send("Emulation.setDeviceMetricsOverride", p, true).await;
    }

    /// A picture of the page, as PNG bytes.
    pub async fn shot(&mut self) -> Vec<u8> {
        let r = self.send("Page.captureScreenshot", json!({ "format": "png" }), true).await;
        base64_decode(r["data"].as_str().expect("data"))
    }
}

fn base64_decode(text: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).expect("base64")
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
