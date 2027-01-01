//! Web Push (specs/alerts.md): the keys of this server, the encrypted content of RFC 8291
//! (`aes128gcm`), the signature of RFC 8292 (VAPID, ES256), the check of an address the
//! browser gave, and the delivery to the push service of the browser.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit as _};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hmac::{Hmac, KeyInit, Mac};
use p256::ecdsa::SigningKey;
use p256::ecdsa::signature::Signer;
use p256::{PublicKey, SecretKey};
use sha2::Sha256;

/// The size of the one record a content is sent in.
const RECORD: u32 = 4096;
/// The longest content: one record less its delimiter and tag.
pub const MAX_CONTENT: usize = RECORD as usize - 1 - 16 - 1;
/// Says who sends (RFC 8292 section 2.1 asks for a contact).
const SUBJECT: &str = "https://github.com/feryadialoi/fleetos";
/// How long a push service keeps an alert for a device that is off.
const TTL_S: u32 = 3600;
/// How long one try of a delivery may take.
const WITHIN: Duration = Duration::from_secs(10);
/// Waits before the two more tries of a delivery that failed.
const AGAIN: [Duration; 2] = [Duration::from_millis(500), Duration::from_millis(1500)];

/// Set only by tests, in milliseconds: the time one try of a delivery may take.
const TIMEOUT_FOR_TESTS: &str = "FLEETOS_TEST_PUSH_TIMEOUT_MS";

fn within() -> Duration {
    std::env::var(TIMEOUT_FOR_TESTS).ok().and_then(|v| v.parse().ok()).map_or(WITHIN, Duration::from_millis)
}

/// Set only by tests: lets a push service on this computer, without `https`, be the address.
const LOCAL_FOR_TESTS: &str = "FLEETOS_TEST_PUSH_ALLOW_LOCAL";

fn local_allowed() -> bool {
    std::env::var_os(LOCAL_FOR_TESTS).is_some_and(|v| v == "1")
}

/// The key file: the private key of this server, 32 bytes, readable by its owner only.
pub fn key_path(home: &Path) -> PathBuf {
    home.join("alerts-key")
}

/// This server's own key, made once.
#[derive(Clone)]
pub struct Vapid {
    key: SigningKey,
}

impl Vapid {
    /// Read the key file, or make it with a new key when there is none.
    pub fn load_or_make(path: &Path) -> std::io::Result<Vapid> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let key = SigningKey::from_slice(&bytes)
                    .map_err(|e| std::io::Error::other(format!("{} is not a key: {e}", path.display())))?;
                Ok(Vapid { key })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut bytes = [0u8; 32];
                loop {
                    random(&mut bytes)?;
                    // Not below the order of the curve one time in 2^32: draw again.
                    if SigningKey::from_slice(&bytes).is_ok() {
                        break;
                    }
                }
                write_private(path, &bytes)?;
                // Two processes may have made one at once: the file that is there is the key.
                Vapid::load(path)
            }
            Err(e) => Err(e),
        }
    }

    fn load(path: &Path) -> std::io::Result<Vapid> {
        let bytes = std::fs::read(path)?;
        let key = SigningKey::from_slice(&bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Vapid { key })
    }

    /// The public key in the form a browser asks for: 65 bytes, base64url.
    pub fn public(&self) -> String {
        let point = self.key.verifying_key().to_sec1_point(false);
        B64.encode(point.as_bytes())
    }

    /// The `Authorization` header for a push service at `audience` (its origin).
    pub fn authorization(&self, audience: &str, now_s: i64) -> String {
        let head = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = serde_json::json!({ "aud": audience, "exp": now_s + 12 * 3600, "sub": SUBJECT });
        let body = B64.encode(claims.to_string());
        let signed = format!("{head}.{body}");
        let signature: p256::ecdsa::Signature = self.key.sign(signed.as_bytes());
        format!("vapid t={signed}.{}, k={}", B64.encode(signature.to_bytes()), self.public())
    }
}

fn random(into: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(into)
}

/// Write a file only its owner can read, with no moment where it is wider than that. It is
/// written under another name and linked, so that a reader never sees half a key, and two
/// processes that make one at once end with the same file: the first.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temp = path.with_extension(format!("{}.new", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
    file.write_all(bytes)?;
    let linked = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

fn mac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    // A key of any length is valid for HMAC.
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("hmac takes any key length");
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

/// The key and the nonce of a record, and the header that says how it is made (RFC 8291 section 3).
struct Derived {
    cek: [u8; 16],
    nonce: [u8; 12],
}

fn derive(ecdh: &[u8], auth: &[u8], ua_public: &[u8], as_public: &[u8], salt: &[u8]) -> Derived {
    let prk_key = mac(auth, &[ecdh]);
    let ikm = mac(&prk_key, &[b"WebPush: info\0", ua_public, as_public, &[1]]);
    let prk = mac(salt, &[&ikm]);
    let cek = mac(&prk, &[b"Content-Encoding: aes128gcm\0", &[1]]);
    let nonce = mac(&prk, &[b"Content-Encoding: nonce\0", &[1]]);
    let (mut c, mut n) = ([0u8; 16], [0u8; 12]);
    c.copy_from_slice(&cek[..16]);
    n.copy_from_slice(&nonce[..12]);
    Derived { cek: c, nonce: n }
}

fn public_of(secret: &SecretKey) -> Vec<u8> {
    secret.public_key().to_sec1_bytes().to_vec()
}

fn ecdh(secret: &SecretKey, public: &PublicKey) -> Vec<u8> {
    let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), public.as_affine());
    shared.raw_secret_bytes().to_vec()
}

/// What `text` is for the device of `ua_public` (65 bytes) and `auth` (16 bytes), with the
/// keys of the sender and the salt that are given. Tests pass those of RFC 8291 appendix A;
/// [`seal`] makes new ones.
pub fn encrypt(text: &[u8], ua_public: &[u8], auth: &[u8], as_secret: &[u8], salt: &[u8; 16]) -> Result<Vec<u8>, String> {
    if text.len() > MAX_CONTENT {
        return Err("the alert is too long".into());
    }
    let ua = PublicKey::from_sec1_bytes(ua_public).map_err(|_| "the device key is not a key".to_owned())?;
    let secret = SecretKey::from_slice(as_secret).map_err(|_| "no key to encrypt with".to_owned())?;
    let as_public = public_of(&secret);
    let d = derive(&ecdh(&secret, &ua), auth, ua_public, &as_public, salt);
    let mut record = text.to_vec();
    // The delimiter of the last record.
    record.push(2);
    let sealed = Aes128Gcm::new((&d.cek).into())
        .encrypt(Nonce::from_slice(&d.nonce), record.as_slice())
        .map_err(|_| "could not encrypt".to_owned())?;
    let mut out = Vec::with_capacity(16 + 4 + 1 + as_public.len() + sealed.len());
    out.extend(salt);
    out.extend(RECORD.to_be_bytes());
    out.push(u8::try_from(as_public.len()).unwrap_or(65));
    out.extend(&as_public);
    out.extend(sealed);
    Ok(out)
}

/// [`encrypt`] with a new key and salt, for a device given as the browser gave it (base64url).
pub fn seal(text: &[u8], p256dh: &str, auth: &str) -> Result<Vec<u8>, String> {
    let ua = B64.decode(p256dh.trim_end_matches('=')).map_err(|_| "the device key is not base64".to_owned())?;
    let auth = B64.decode(auth.trim_end_matches('=')).map_err(|_| "the device secret is not base64".to_owned())?;
    let (mut salt, mut secret) = ([0u8; 16], [0u8; 32]);
    random(&mut salt).map_err(|e| e.to_string())?;
    loop {
        random(&mut secret).map_err(|e| e.to_string())?;
        if SecretKey::from_slice(&secret).is_ok() {
            break;
        }
    }
    encrypt(text, &ua, &auth, &secret, &salt)
}

/// What the device does with a body: the text in it. For tests of what was sent.
pub fn decrypt(body: &[u8], ua_secret: &[u8], ua_public: &[u8], auth: &[u8]) -> Result<Vec<u8>, String> {
    let short = || "the body is cut short".to_owned();
    let (salt, rest) = body.split_at_checked(16).ok_or_else(short)?;
    let (_, rest) = rest.split_at_checked(4).ok_or_else(short)?;
    let (len, rest) = rest.split_first().ok_or_else(short)?;
    let (as_public, sealed) = rest.split_at_checked(usize::from(*len)).ok_or_else(short)?;
    let secret = SecretKey::from_slice(ua_secret).map_err(|_| "no key to decrypt with".to_owned())?;
    let sender = PublicKey::from_sec1_bytes(as_public).map_err(|_| "the sender key is not a key".to_owned())?;
    let d = derive(&ecdh(&secret, &sender), auth, ua_public, as_public, salt);
    let mut text = Aes128Gcm::new((&d.cek).into())
        .decrypt(Nonce::from_slice(&d.nonce), sealed)
        .map_err(|_| "could not decrypt".to_owned())?;
    while text.pop().ok_or_else(short)? == 0 {}
    Ok(text)
}

/// Whether the keys a browser gave are the ones of a device: its public key (65 bytes, a point
/// of the curve) and its secret (16 bytes).
pub fn check_keys(p256dh: &str, auth: &str) -> Result<(), String> {
    let key = B64.decode(p256dh.trim_end_matches('=')).map_err(|_| "the device key is not base64".to_owned())?;
    PublicKey::from_sec1_bytes(&key).map_err(|_| "the device key is not a key".to_owned())?;
    match B64.decode(auth.trim_end_matches('=')) {
        Ok(a) if a.len() == 16 => Ok(()),
        _ => Err("the device secret is not 16 bytes of base64".into()),
    }
}

/// Whether an address is one of the public internet: not this computer, not the local network.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_multicast()
                || v.is_documentation()
                // Shared address space of carriers (100.64.0.0/10).
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                // 0.0.0.0/8 and 240.0.0.0/4.
                || o[0] == 0
                || o[0] >= 240)
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v.segments();
            !(v.is_loopback()
                || v.is_unspecified()
                || v.is_multicast()
                // Unique local fc00::/7 and link local fe80::/10.
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                // Documentation 2001:db8::/32 and the old site local fec0::/10.
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] & 0xffc0) == 0xfec0)
        }
    }
}

/// An address the browser gave, checked: where to connect, so that what was checked is what is used.
#[derive(Debug, Clone)]
pub struct Checked {
    pub url: reqwest::Url,
    pub host: String,
    pub addr: SocketAddr,
}

impl Checked {
    /// `https://host:port`, whom the signature is for.
    pub fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }
}

/// Only `https`, and none that is or resolves inside this network (specs/alerts.md R-007).
pub async fn check(endpoint: &str) -> Result<Checked, String> {
    let url = reqwest::Url::parse(endpoint).map_err(|_| "that is not an address".to_owned())?;
    let local = local_allowed();
    if url.scheme() != "https" && !(local && url.scheme() == "http") {
        return Err("a push address must be https".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("a push address has no sign-in in it".into());
    }
    let host = url.host_str().ok_or("that address has no host")?.to_owned();
    let port = url.port_or_known_default().ok_or("that address has no port")?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let found: Vec<SocketAddr> = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((bare, port)))
            .await
            .map_err(|_| format!("{host} did not answer in time"))?
            .map_err(|_| format!("{host} is not known"))?
            .collect(),
    };
    if found.is_empty() {
        return Err(format!("{host} is not known"));
    }
    // One inside the network is enough to refuse: the name could be asked again and answer it.
    if !local && found.iter().any(|a| !is_public(a.ip())) {
        return Err("a push address inside this network is not used".into());
    }
    Ok(Checked { url, host, addr: found[0] })
}

/// How a delivery ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
    Done,
    /// The push service says the device is gone (404 or 410).
    Gone,
    Failed(String),
}

/// Send `body` (made by [`seal`]) to the device at `endpoint`. A failure other than a gone
/// device is tried again twice when `again`: an alert is, a try the person waits for is not.
pub async fn deliver(vapid: &Vapid, endpoint: &str, body: Vec<u8>, again: bool) -> Sent {
    let mut last = String::new();
    let waits = if again { &AGAIN[..] } else { &[] };
    for (i, wait) in std::iter::once(&Duration::ZERO).chain(waits.iter()).enumerate() {
        if i > 0 {
            tokio::time::sleep(*wait).await;
        }
        // Checked again each time: the name is asked anew and may answer another address.
        let checked = match check(endpoint).await {
            Ok(c) => c,
            Err(e) => return Sent::Failed(e),
        };
        match once(vapid, &checked, body.clone()).await {
            Ok(404 | 410) => return Sent::Gone,
            Ok(code) if (200..300).contains(&code) => return Sent::Done,
            Ok(code) => last = format!("the push service answered {code}"),
            Err(e) => last = e,
        }
    }
    Sent::Failed(last)
}

async fn once(vapid: &Vapid, to: &Checked, body: Vec<u8>) -> Result<u16, String> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let client = reqwest::Client::builder()
        .timeout(within())
        // Connect to the address that was checked, whatever the name says now.
        .resolve(&to.host, to.addr)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())?;
    let res = client
        .post(to.url.clone())
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("TTL", TTL_S.to_string())
        .header("Urgency", "high")
        .header("Authorization", vapid.authorization(&to.origin(), now))
        .body(body)
        .send()
        .await
        .map_err(|e| format!("it could not be reached: {}", e.without_url()))?;
    Ok(res.status().as_u16())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Vec<u8> {
        B64.decode(s.replace([' ', '\n'], "")).expect("base64")
    }

    // spec: alerts.AC-004
    #[test]
    fn the_example_of_rfc_8291_appendix_a_gives_its_bytes() {
        let plain = d("V2hlbiBJIGdyb3cgdXAsIEkgd2FudCB0byBiZSBhIHdhdGVybWVsb24");
        assert_eq!(plain, b"When I grow up, I want to be a watermelon");
        let ua_public = d("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4");
        let auth = d("BTBZMqHH6r4Tts7J_aSIgg");
        let as_secret = d("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw");
        let salt: [u8; 16] = d("DGv6ra1nlYgDCS1FRnbzlw").try_into().expect("16 bytes");
        let got = encrypt(&plain, &ua_public, &auth, &as_secret, &salt).expect("encrypts");
        // The header of 86 octets and the ciphertext, as the RFC gives them.
        let header = d("DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8");
        let cipher = d("8pfeW0KbunFT06SuDKoJH9Ql87S1QUrd irN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ");
        assert_eq!(header.len(), 86);
        assert_eq!(&got[..86], &header[..]);
        assert_eq!(&got[86..], &cipher[..]);
        // And the device reads it back.
        let ua_secret = d("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94");
        assert_eq!(decrypt(&got, &ua_secret, &ua_public, &auth).expect("decrypts"), plain);
    }

    #[test]
    fn a_new_seal_is_read_by_its_device() {
        let secret = [7u8; 32];
        let key = SecretKey::from_slice(&secret).expect("key");
        let public = public_of(&key);
        let auth = [9u8; 16];
        let body = seal(b"Run the checkout tests", &B64.encode(&public), &B64.encode(auth)).expect("seals");
        assert_eq!(decrypt(&body, &secret, &public, &auth).expect("decrypts"), b"Run the checkout tests");
        // A second seal of the same text is not the same bytes: the keys and the salt are new.
        assert_ne!(body, seal(b"Run the checkout tests", &B64.encode(&public), &B64.encode(auth)).expect("seals"));
    }

    #[test]
    fn a_too_long_alert_is_refused() {
        let key = SecretKey::from_slice(&[7u8; 32]).expect("key");
        let long = vec![b'a'; MAX_CONTENT + 1];
        assert!(seal(&long, &B64.encode(public_of(&key)), &B64.encode([1u8; 16])).is_err());
    }

    #[test]
    fn the_signature_of_the_key_checks_with_its_public_key() {
        use p256::ecdsa::signature::Verifier;
        let dir = tempfile::tempdir().expect("dir");
        let path = key_path(dir.path());
        let vapid = Vapid::load_or_make(&path).expect("made");
        let header = vapid.authorization("https://push.example", 1_800_000_000);
        let (t, k) = header.strip_prefix("vapid t=").and_then(|r| r.split_once(", k=")).expect("form");
        let (signed, signature) = t.rsplit_once('.').expect("jwt");
        let public = p256::ecdsa::VerifyingKey::from_sec1_bytes(&d(k)).expect("public key");
        let sig = p256::ecdsa::Signature::from_slice(&d(signature)).expect("signature");
        public.verify(signed.as_bytes(), &sig).expect("verifies");
        let claims: serde_json::Value = serde_json::from_slice(&d(signed.split('.').nth(1).expect("claims"))).expect("json");
        assert_eq!(claims["aud"], "https://push.example");
        // The same key is read again, not made again, and only its owner reads the file.
        assert_eq!(Vapid::load_or_make(&path).expect("read").public(), vapid.public());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).expect("file").permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn the_local_network_is_not_public() {
        for ip in ["127.0.0.1", "10.0.0.5", "192.168.1.1", "172.16.0.1", "169.254.1.1", "100.64.0.1", "0.0.0.0", "::1", "fe80::1", "fd00::1", "::ffff:10.0.0.1"] {
            assert!(!is_public(ip.parse().expect("ip")), "{ip}");
        }
        for ip in ["8.8.8.8", "142.250.1.1", "2607:f8b0:4004::1"] {
            assert!(is_public(ip.parse().expect("ip")), "{ip}");
        }
    }
}
