//! A push service of our own for the tests of alerts (specs/alerts.md), and the device it
//! would push to: it keeps what it is sent, answers with a status chosen per path, and opens
//! a body with the device's keys the way a browser does.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::Value;

/// One push the service got.
#[derive(Clone, Debug)]
pub struct Hit {
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub at: Instant,
}

pub struct PushStub {
    pub addr: String,
    hits: Arc<Mutex<Vec<Hit>>>,
    codes: Arc<Mutex<HashMap<String, u16>>>,
    slow: Arc<Mutex<HashMap<String, u64>>>,
}

impl PushStub {
    pub fn start() -> PushStub {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let codes: Arc<Mutex<HashMap<String, u16>>> = Arc::new(Mutex::new(HashMap::new()));
        let slow: Arc<Mutex<HashMap<String, u64>>> = Arc::new(Mutex::new(HashMap::new()));
        let (h, c, w) = (hits.clone(), codes.clone(), slow.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (h, c, w) = (h.clone(), c.clone(), w.clone());
                std::thread::spawn(move || serve(stream, &h, &c, &w));
            }
        });
        PushStub { addr, hits, codes, slow }
    }

    /// The address of a device that this service pushes to: `path` says which.
    pub fn endpoint(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// What the service answers at `path` from now on; 201 until then.
    pub fn answer(&self, path: &str, code: u16) {
        self.codes.lock().expect("codes").insert(path.to_owned(), code);
    }

    /// Make the service wait `ms` before it answers at `path`.
    pub fn slow(&self, path: &str, ms: u64) {
        self.slow.lock().expect("slow").insert(path.to_owned(), ms);
    }

    pub fn hits(&self, path: &str) -> Vec<Hit> {
        self.hits.lock().expect("hits").iter().filter(|h| h.path == path).cloned().collect()
    }

    /// Wait for `n` pushes at `path`.
    pub fn wait(&self, path: &str, n: usize, within: Duration) -> Vec<Hit> {
        let end = Instant::now() + within;
        loop {
            let got = self.hits(path);
            if got.len() >= n || Instant::now() > end {
                return got;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn serve(mut s: std::net::TcpStream, hits: &Mutex<Vec<Hit>>, codes: &Mutex<HashMap<String, u16>>, slow: &Mutex<HashMap<String, u64>>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let (head_end, len) = loop {
        let Ok(n) = s.read(&mut buf) else { return };
        if n == 0 {
            return;
        }
        raw.extend(&buf[..n]);
        let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
        let head = String::from_utf8_lossy(&raw[..at]).to_lowercase();
        let len = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        break (at + 4, len);
    };
    while raw.len() < head_end + len {
        let Ok(n) = s.read(&mut buf) else { return };
        if n == 0 {
            return;
        }
        raw.extend(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let mut lines = head.lines();
    let path = lines.next().unwrap_or("").split_whitespace().nth(1).unwrap_or("").to_owned();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
        .collect();
    let wait = slow.lock().expect("slow").get(&path).copied().unwrap_or(0);
    let code = codes.lock().expect("codes").get(&path).copied().unwrap_or(201);
    hits.lock().expect("hits").push(Hit { path, headers, body: raw[head_end..head_end + len].to_vec(), at: Instant::now() });
    std::thread::sleep(Duration::from_millis(wait));
    let _ = write!(s, "HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
}

/// A phone: the keys its browser makes when it signs up for pushes.
pub struct Device {
    secret: [u8; 32],
    public: Vec<u8>,
    auth: [u8; 16],
}

impl Device {
    pub fn new(seed: u8) -> Device {
        let secret = [seed; 32];
        let public = p256::SecretKey::from_slice(&secret).expect("key").public_key().to_sec1_bytes().to_vec();
        Device { secret, public, auth: [seed; 16] }
    }

    pub fn p256dh(&self) -> String {
        B64.encode(&self.public)
    }

    pub fn auth(&self) -> String {
        B64.encode(self.auth)
    }

    /// What the body of a push says, when it is for this device.
    pub fn read(&self, hit: &Hit) -> Value {
        assert_eq!(hit.headers.get("content-encoding").map(String::as_str), Some("aes128gcm"));
        let text = fleetos_daemon::push::decrypt(&hit.body, &self.secret, &self.public, &self.auth).expect("it is for this device");
        serde_json::from_slice(&text).expect("json")
    }
}

/// The `Authorization` header of a push, whose key it names and whom it is for.
pub fn vapid(hit: &Hit) -> (String, String) {
    let auth = hit.headers.get("authorization").expect("an authorization");
    let (t, k) = auth.strip_prefix("vapid t=").and_then(|r| r.split_once(", k=")).expect("vapid form");
    let claims = t.split('.').nth(1).expect("claims");
    let claims: Value = serde_json::from_slice(&B64.decode(claims).expect("base64")).expect("json");
    (k.to_owned(), claims["aud"].as_str().unwrap_or("").to_owned())
}
