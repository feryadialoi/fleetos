//! fleetosd to fleetosd over QUIC, DESIGN.md section 12.1.
//!
//! Each daemon has one self-signed certificate (`$FLEETOS_HOME/mesh/`), made on first start.
//! Peers are paired by exchanging certificate fingerprints out of band (`fleetos pair`), and both
//! sides check them: TLS 1.3 with mutual authentication, where the only thing trusted is the
//! SHA-256 of the other side's certificate. No CA, no hostnames.
//!
//! On a connection, either side opens one bidirectional stream per request: a JSON request,
//! then a JSON response, each ended by finishing the stream. A request that ends in a newline
//! instead keeps its stream open (`open`): one line answers it, then both sides send what they
//! agreed on, such as a terminal.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::DistinguishedName;
use rustls::SignatureScheme;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

pub use quinn::{Connection, RecvStream, SendStream};

/// Largest request or response accepted on a stream.
pub const MAX_FRAME: usize = 4 << 20;
const ALPN: &[u8] = b"fleetos/1";
/// The TLS server name both sides use; it is never checked, the fingerprint is.
const SERVER_NAME: &str = "fleetos";

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct MeshError(pub String);

macro_rules! mesh_from {
    ($($t:ty),*) => {$(
        impl From<$t> for MeshError {
            fn from(e: $t) -> Self {
                MeshError(e.to_string())
            }
        }
    )*};
}
mesh_from!(
    std::io::Error,
    rustls::Error,
    quinn::ConnectError,
    quinn::ConnectionError,
    quinn::WriteError,
    quinn::ReadToEndError,
    quinn::ClosedStream,
    serde_json::Error,
    rcgen::Error
);

pub type Result<T> = std::result::Result<T, MeshError>;

/// SHA-256 of a DER certificate, lowercase hex.
pub fn fingerprint(der: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A fingerprint as the user may paste it: hex, any case, `:` or spaces allowed.
pub fn normalize_fingerprint(s: &str) -> Option<String> {
    let hex: String = s
        .chars()
        .filter(|c| !matches!(c, ':' | ' '))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())).then_some(hex)
}

/// This daemon's certificate and key.
#[derive(Debug)]
pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    pub fingerprint: String,
}

impl Identity {
    /// Load `dir/cert.der` and `dir/key.der`, or make them (key file mode 0600).
    pub fn load_or_create(dir: &Path) -> Result<Identity> {
        let (cert_path, key_path) = (dir.join("cert.der"), dir.join("key.der"));
        if !cert_path.exists() || !key_path.exists() {
            std::fs::create_dir_all(dir)?;
            let made = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_owned()])?;
            write_private(&key_path, &made.signing_key.serialize_der())?;
            std::fs::write(&cert_path, made.cert.der())?;
        }
        let cert = CertificateDer::from(std::fs::read(&cert_path)?);
        let key = PrivatePkcs8KeyDer::from(std::fs::read(&key_path)?);
        Ok(Identity {
            fingerprint: fingerprint(&cert),
            cert,
            key,
        })
    }

    fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)
}

/// Paired peers: fingerprint -> the local label for that host. Shared with the TLS verifier,
/// so pairing and unpairing take effect for the next handshake without a restart.
pub type Trust = Arc<RwLock<HashMap<String, String>>>;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    // Keep NAT mappings open, so a host that cannot be dialed can still be reached back.
    t.keep_alive_interval(Some(Duration::from_secs(10)));
    t.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(Duration::from_secs(60)).unwrap_or(quinn::VarInt::MAX.into()),
    ));
    Arc::new(t)
}

/// Checks the server's certificate against the one fingerprint we paired with.
#[derive(Debug)]
struct PinnedServer {
    expect: String,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if fingerprint(end_entity) == self.expect {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "server certificate does not match the paired fingerprint".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Accepts a client only if its certificate's fingerprint is paired.
#[derive(Debug)]
struct PinnedClients {
    trust: Trust,
    algs: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for PinnedClients {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity);
        let known = self
            .trust
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&fp);
        if known {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "client certificate {fp} is not paired"
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// One QUIC endpoint: always able to dial, and accepting once [`Mesh::listen`] is called.
pub struct Mesh {
    endpoint: quinn::Endpoint,
    identity: Identity,
    trust: Trust,
}

impl Mesh {
    /// A dial-only endpoint on an ephemeral port. Nothing is accepted until `listen`.
    pub fn new(identity: Identity, trust: Trust) -> Result<Mesh> {
        let endpoint = quinn::Endpoint::client(SocketAddr::from(([0, 0, 0, 0], 0)))?;
        Ok(Mesh {
            endpoint,
            identity,
            trust,
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.identity.fingerprint
    }

    /// Move to `addr` and start accepting paired clients. Open connections migrate.
    pub fn listen(&self, addr: SocketAddr) -> Result<()> {
        let algs = provider().signature_verification_algorithms;
        let mut tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(PinnedClients {
                trust: self.trust.clone(),
                algs,
            }))
            .with_single_cert(vec![self.identity.cert.clone()], self.identity.key())?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let quic = QuicServerConfig::try_from(tls).map_err(|e| MeshError(e.to_string()))?;
        let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(quic));
        cfg.transport_config(transport());
        self.endpoint.rebind(std::net::UdpSocket::bind(addr)?)?;
        self.endpoint.set_server_config(Some(cfg));
        Ok(())
    }

    /// Close every connection, telling the peers, and wait briefly for that to go out.
    pub async fn close(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Dial a peer and check that it presents the paired certificate.
    pub async fn connect(&self, addr: SocketAddr, expect: &str) -> Result<Connection> {
        let algs = provider().signature_verification_algorithms;
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedServer {
                expect: expect.to_owned(),
                algs,
            }))
            .with_client_auth_cert(vec![self.identity.cert.clone()], self.identity.key())?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let quic = QuicClientConfig::try_from(tls).map_err(|e| MeshError(e.to_string()))?;
        let mut cfg = quinn::ClientConfig::new(Arc::new(quic));
        cfg.transport_config(transport());
        let conn = self.endpoint.connect_with(cfg, addr, SERVER_NAME)?.await?;
        Ok(conn)
    }

    /// The next paired client that finished its handshake, with its label. `None` once the
    /// endpoint is closed. Failed handshakes (unpaired clients) are skipped.
    pub async fn accept(&self) -> Option<(String, Connection)> {
        loop {
            let incoming = self.endpoint.accept().await?;
            match incoming.await {
                Ok(conn) => match self.label_of(&conn) {
                    Some(label) => return Some((label, conn)),
                    None => conn.close(1u32.into(), b"not paired"),
                },
                Err(e) => eprintln!("fleetos mesh: refused a connection: {e}"),
            }
        }
    }

    /// The label of the paired host on the other end of `conn`.
    pub fn label_of(&self, conn: &Connection) -> Option<String> {
        let certs = conn
            .peer_identity()?
            .downcast::<Vec<CertificateDer<'static>>>()
            .ok()?;
        let fp = fingerprint(certs.first()?);
        self.trust
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&fp)
            .cloned()
    }
}

/// Send one request on a new stream and read the response.
pub async fn request(conn: &Connection, req: &Value) -> Result<Value> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&serde_json::to_vec(req)?).await?;
    send.finish()?;
    let buf = recv.read_to_end(MAX_FRAME).await?;
    Ok(serde_json::from_slice(&buf)?)
}

/// A stream that stays open after its request, as each side holds it.
pub struct Open {
    pub send: SendStream,
    pub recv: BufReader<RecvStream>,
}

/// A line of JSON, or the whole stream when it ends without one: the value, and whether the
/// stream goes on.
async fn read_json(recv: &mut BufReader<RecvStream>) -> Result<(Value, bool)> {
    let mut buf = Vec::new();
    let most = MAX_FRAME as u64 + 1;
    recv.take(most).read_until(b'\n', &mut buf).await.map_err(|e| MeshError(e.to_string()))?;
    if buf.len() > MAX_FRAME {
        return Err(MeshError("too long".into()));
    }
    let goes_on = buf.last() == Some(&b'\n');
    Ok((serde_json::from_slice(&buf)?, goes_on))
}

/// Send `req` on a stream that stays open: the answer to it, and the stream.
pub async fn open(conn: &Connection, req: &Value) -> Result<(Value, Open)> {
    let (mut send, recv) = conn.open_bi().await?;
    let mut recv = BufReader::new(recv);
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    send.write_all(&line).await?;
    let (answer, _) = read_json(&mut recv).await?;
    Ok((answer, Open { send, recv }))
}

/// Answer the requests the other side opens on `conn` until it closes: `handler` those with one
/// answer, `opened` those whose stream stays open.
pub async fn serve<F, Fut, G, Gut>(conn: Connection, handler: F, opened: G)
where
    F: Fn(Value) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Value> + Send,
    G: Fn(Value, Open) -> Gut + Clone + Send + Sync + 'static,
    Gut: std::future::Future<Output = ()> + Send,
{
    while let Ok((mut send, recv)) = conn.accept_bi().await {
        let h = handler.clone();
        let opened = opened.clone();
        tokio::spawn(async move {
            let mut recv = BufReader::new(recv);
            let resp = match read_json(&mut recv).await {
                Ok((req, true)) => return opened(req, Open { send, recv }).await,
                Ok((req, false)) => h(req).await,
                Err(e) => {
                    serde_json::json!({ "ok": false, "reason": "bad_request", "message": e.to_string() })
                }
            };
            let bytes = serde_json::to_vec(&resp).unwrap_or_default();
            if send.write_all(&bytes).await.is_ok() {
                let _ = send.finish();
                let _ = send.stopped().await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn trust(pairs: &[(&str, &str)]) -> Trust {
        Arc::new(RwLock::new(
            pairs
                .iter()
                .map(|(fp, l)| ((*fp).to_owned(), (*l).to_owned()))
                .collect(),
        ))
    }

    #[test]
    fn fingerprints_normalize() {
        let fp = "AB:cd".repeat(16).replace(':', "");
        assert_eq!(
            normalize_fingerprint(&"AB:CD:".repeat(16)),
            Some(fp.to_lowercase())
        );
        assert_eq!(normalize_fingerprint("abc"), None);
        assert_eq!(normalize_fingerprint(&"zz".repeat(32)), None);
    }

    #[test]
    fn identity_is_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("fleetos-mesh-id-{}", std::process::id()));
        let a = Identity::load_or_create(&dir).expect("create");
        let b = Identity::load_or_create(&dir).expect("load");
        assert_eq!(a.fingerprint, b.fingerprint);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("key.der"))
            .expect("key")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn temp_identity(tag: &str) -> Identity {
        let dir = std::env::temp_dir().join(format!("fleetos-mesh-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Identity::load_or_create(&dir).expect("identity")
    }

    /// Real QUIC over loopback: paired peers talk both ways, an unpaired client and a wrong
    /// server fingerprint are refused.
    #[tokio::test]
    async fn paired_hosts_talk_and_strangers_are_refused() {
        let (a_id, b_id, c_id) = (temp_identity("a"), temp_identity("b"), temp_identity("c"));
        let (a_fp, b_fp) = (a_id.fingerprint.clone(), b_id.fingerprint.clone());
        let a = Mesh::new(a_id, trust(&[(&b_fp, "bee")])).expect("a");
        let b = Arc::new(Mesh::new(b_id, trust(&[(&a_fp, "ay")])).expect("b"));
        let c = Mesh::new(c_id, trust(&[(&b_fp, "bee")])).expect("c");
        b.listen("127.0.0.1:0".parse().expect("addr"))
            .expect("listen");
        let b_addr = SocketAddr::from(([127, 0, 0, 1], b.local_addr().expect("addr").port()));

        let server = b.clone();
        let accepted = tokio::spawn(async move {
            let (label, conn) = server.accept().await.expect("accept");
            // The server asks the client something over the same connection.
            let back = request(&conn, &json!({ "q": "from b" }))
                .await
                .expect("b asks a");
            tokio::spawn(serve(
                conn,
                |v: Value| async move { json!({ "echo": v }) },
                |v: Value, mut s: Open| async move {
                    s.send.write_all(format!("{v}\n").as_bytes()).await.expect("answer");
                    tokio::io::copy(&mut s.recv, &mut s.send).await.expect("echo");
                },
            ));
            // Keep accepting, as fleetosd does, so later handshakes are answered (or refused).
            tokio::spawn(async move { while server.accept().await.is_some() {} });
            (label, back)
        });

        let conn = a.connect(b_addr, &b_fp).await.expect("a dials b");
        assert_eq!(a.label_of(&conn).as_deref(), Some("bee"));
        tokio::spawn(serve(
            conn.clone(),
            |_v: Value| async move { json!({ "a": "here" }) },
            |_v, _s| async {},
        ));
        let (label, back) = accepted.await.expect("join");
        assert_eq!(label, "ay");
        assert_eq!(back, json!({ "a": "here" }));
        let got = request(&conn, &json!({ "n": 1 })).await.expect("request");
        assert_eq!(got, json!({ "echo": { "n": 1 } }));
        let (answer, mut s) = open(&conn, &json!({ "n": 2 })).await.expect("open");
        assert_eq!(answer, json!({ "n": 2 }));
        for word in ["one", "two"] {
            s.send.write_all(word.as_bytes()).await.expect("send");
            let mut back = [0u8; 3];
            s.recv.read_exact(&mut back).await.expect("back");
            assert_eq!(back, word.as_bytes());
        }

        // c is not paired with b: the handshake or the first request fails.
        let stranger = tokio::time::timeout(Duration::from_secs(10), async {
            match c.connect(b_addr, &b_fp).await {
                Ok(conn) => request(&conn, &json!({})).await.is_err(),
                Err(_) => true,
            }
        })
        .await
        .expect("a refusal must come quickly");
        assert!(stranger, "an unpaired client must be refused");
        // a expecting another fingerprint refuses b.
        assert!(a.connect(b_addr, &"0".repeat(64)).await.is_err());
    }
}
