//! Who may open the console page of a server, and which computers join it
//! (specs/console-access.md): sign-in with Google, the browser's session, and `fleetos login`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use fleetos_daemon::Client;
use fleetos_daemon::client::ClientError;
use fleetos_daemon::config::LoginConfig;
use openidconnect::core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, IssuerUrl, Nonce, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, broadcast};

/// The session, and the browser's part of a sign-in under way. `__Host-` ties a cookie to this
/// very host over https.
pub const SESSION: &str = "__Host-fleetos";
pub const SIGNING_IN: &str = "__Host-fleetos-signin";

const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
/// Google publishes a new signing key well before it uses it.
const METADATA_TTL: Duration = Duration::from_secs(3600);

/// How long a person has to finish at Google, or to decide on a computer.
const DECIDE_WITHIN: Duration = Duration::from_secs(600);
/// How long an approved computer has to take the answer.
const TAKE_WITHIN: Duration = Duration::from_secs(120);
/// At most this many of each at once, since anyone can start one. Then the oldest goes.
const OPEN: usize = 1000;

/// Lowercase hex SHA-256: the only form of a secret that is kept.
pub fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

struct SignIn {
    state: String,
    nonce: String,
    verifier: String,
    /// The path to go to afterwards.
    next: String,
    at: Instant,
}

/// A computer that asks to join.
struct Join {
    name: String,
    fingerprint: String,
    /// The hash of the secret its `fleetos login` holds.
    challenge: String,
    /// Yes, no, or not decided.
    allowed: Option<bool>,
    at: Instant,
}

impl Join {
    fn over(&self) -> bool {
        self.at.elapsed() > if self.allowed.is_some() { TAKE_WITHIN } else { DECIDE_WITHIN }
    }
}

/// What a computer's `fleetos login` is told.
pub enum Answer {
    Waiting,
    No(&'static str),
    Joined { name: String, fingerprint: String },
}

pub struct Login {
    pub cfg: LoginConfig,
    http: reqwest::Client,
    /// Fetched at the first sign-in and again after a while: it holds keys that change.
    metadata: tokio::sync::Mutex<Option<(Instant, CoreProviderMetadata)>>,
    signing_in: Mutex<HashMap<String, SignIn>>,
    joins: Mutex<HashMap<String, Join>>,
    decided: Notify,
    /// The hash of each session that ended, or `*`: its open streams close.
    pub ended: broadcast::Sender<String>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn make_room<T>(open: &mut HashMap<String, T>, at: impl Fn(&T) -> Instant) {
    while open.len() >= OPEN {
        let Some(oldest) = open.iter().min_by_key(|(_, v)| at(v)).map(|(k, _)| k.clone()) else {
            return;
        };
        open.remove(&oldest);
    }
}

/// A path on this page to go to after signing in, never another site.
fn own_path(next: &str) -> String {
    let own = next.starts_with('/')
        && !next.starts_with("//")
        && next.chars().all(|c| c.is_ascii_alphanumeric() || "/?=&-_".contains(c));
    if own { next.to_owned() } else { "/".to_owned() }
}

impl Login {
    pub fn new(cfg: LoginConfig) -> Result<Login, String> {
        // Without redirects: the provider must not send us elsewhere.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(PROVIDER_TIMEOUT)
            .build()
            .map_err(|e| e.to_string())?;
        let (ended, _) = broadcast::channel(64);
        Ok(Login {
            cfg,
            http,
            metadata: Default::default(),
            signing_in: Default::default(),
            joins: Default::default(),
            decided: Notify::new(),
            ended,
        })
    }

    async fn metadata(&self) -> Result<CoreProviderMetadata, String> {
        // Held while fetching, so many sign-ins at once fetch it once.
        let mut kept = self.metadata.lock().await;
        if let Some((at, m)) = kept.as_ref().filter(|(at, _)| at.elapsed() < METADATA_TTL) {
            let _ = at;
            return Ok(m.clone());
        }
        let issuer = IssuerUrl::new(self.cfg.issuer.clone()).map_err(|e| e.to_string())?;
        let m = CoreProviderMetadata::discover_async(issuer, &self.http)
            .await
            .map_err(|e| format!("cannot reach the sign-in provider: {e}"))?;
        *kept = Some((Instant::now(), m.clone()));
        Ok(m)
    }

    fn redirect_url(&self) -> Result<RedirectUrl, String> {
        RedirectUrl::new(format!("{}/auth/google/callback", self.cfg.url)).map_err(|e| e.to_string())
    }

    /// Start a sign-in: the browser's cookie, and where to send it.
    pub async fn start(&self, next: &str) -> Result<(String, String), String> {
        let client = CoreClient::from_provider_metadata(
            self.metadata().await?,
            ClientId::new(self.cfg.google_client_id.clone()),
            Some(ClientSecret::new(self.cfg.google_client_secret.clone())),
        )
        .set_redirect_uri(self.redirect_url()?);
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, state, nonce) = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .add_scope(Scope::new("email".into()))
            // On a shared computer the last person's account must not be taken silently.
            .add_extra_param("prompt", "select_account")
            .set_pkce_challenge(challenge)
            .url();
        let cookie = crate::web::new_token()?;
        let mut open = lock(&self.signing_in);
        open.retain(|_, s| s.at.elapsed() < DECIDE_WITHIN);
        make_room(&mut open, |s| s.at);
        open.insert(
            hash(&cookie),
            SignIn {
                state: state.secret().clone(),
                nonce: nonce.secret().clone(),
                verifier: verifier.secret().clone(),
                next: own_path(next),
                at: Instant::now(),
            },
        );
        Ok((cookie, url.to_string()))
    }

    /// Finish the sign-in this browser started: the token of its new session and where to go.
    pub async fn finish(
        &self,
        daemon: &Client,
        cookie: &str,
        code: &str,
        state: &str,
    ) -> Result<(String, String), String> {
        // Taken out first, so a callback works once whatever comes of it.
        let s = lock(&self.signing_in)
            .remove(&hash(cookie))
            .filter(|s| s.at.elapsed() < DECIDE_WITHIN && crate::web::same(&s.state, state))
            .ok_or("This sign-in ran out or was not started in this browser. Try again.")?;
        let client = CoreClient::from_provider_metadata(
            self.metadata().await?,
            ClientId::new(self.cfg.google_client_id.clone()),
            Some(ClientSecret::new(self.cfg.google_client_secret.clone())),
        )
        .set_redirect_uri(self.redirect_url()?);
        let refused = |e: String| {
            eprintln!("fleetosd: a sign-in failed: {e}");
            "Google's answer was not valid. Try again.".to_owned()
        };
        let token = client
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .map_err(|e| refused(e.to_string()))?
            .set_pkce_verifier(PkceCodeVerifier::new(s.verifier))
            .request_async(&self.http)
            .await
            .map_err(|e| refused(e.to_string()))?;
        let id = token.id_token().ok_or_else(|| refused("no ID token".into()))?;
        // Checks signature, issuer, audience, expiry and nonce.
        let claims = id
            .claims(&client.id_token_verifier(), &Nonce::new(s.nonce))
            .map_err(|e| refused(e.to_string()))?;
        let email = claims.email().map(|e| e.as_str().to_lowercase()).unwrap_or_default();
        if !claims.email_verified().unwrap_or(false) || !self.cfg.owners.contains(&email) {
            eprintln!("fleetosd: {email:?} may not sign in: not in [login] owners, or not verified");
            return Err(format!("{email} may not open this page. Sign in with another account."));
        }
        let session = crate::web::new_token()?;
        let add = json!({ "as": "human", "op": "add", "hash": hash(&session), "email": email,
            "sub": claims.subject().as_str() });
        daemon.call("web_session", add).await.map_err(|e| e.to_string())?;
        Ok((session, s.next))
    }

    /// Whose session `token` is, and for how many seconds more.
    pub async fn session(&self, daemon: &Client, token: &str) -> Option<(String, u64)> {
        let get = json!({ "as": "human", "op": "get", "hash": hash(token) });
        let got: Value = daemon.call("web_session", get).await.ok()?;
        let email = got["email"].as_str()?.to_owned();
        let left = got["expires"].as_i64()? - time::OffsetDateTime::now_utc().unix_timestamp();
        // Taken out of the owners: a session made before does not outlive that.
        self.cfg.owners.contains(&email).then_some(())?;
        Some((email, u64::try_from(left).ok()?))
    }

    /// End the session of `token`, or every session.
    pub async fn end(&self, daemon: &Client, token: &str, all: bool) -> Result<(), String> {
        let what = if all { "*".to_owned() } else { hash(token) };
        let end = if all {
            json!({ "as": "human", "op": "end_all" })
        } else {
            json!({ "as": "human", "op": "end", "hash": what })
        };
        daemon.call("web_session", end).await.map_err(|e| e.to_string())?;
        // Nothing open is no error.
        let _ = self.ended.send(what);
        Ok(())
    }

    /// A computer asks to join: the code its person compares.
    pub fn ask(&self, name: &str, fingerprint: &str, challenge: &str) -> Result<String, String> {
        let hex = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let named = !name.is_empty() && name.len() <= 64 && name.chars().all(|c| !c.is_control());
        if !named || !hex(fingerprint) || !hex(challenge) {
            return Err("not a request of fleetos login".into());
        }
        let mut joins = lock(&self.joins);
        joins.retain(|_, j| !j.over());
        make_room(&mut joins, |j| j.at);
        let code = crate::web::new_token()?[..8].to_uppercase();
        let code = format!("{}-{}", &code[..4], &code[4..]);
        joins.insert(
            code.clone(),
            Join {
                name: name.to_owned(),
                fingerprint: fingerprint.to_lowercase(),
                challenge: challenge.to_lowercase(),
                allowed: None,
                at: Instant::now(),
            },
        );
        Ok(code)
    }

    /// The name of the computer that waits with `code`.
    pub fn asking(&self, code: &str) -> Option<String> {
        let joins = lock(&self.joins);
        joins.get(code).filter(|j| !j.over() && j.allowed.is_none()).map(|j| j.name.clone())
    }

    /// The owner's decision on the computer with `code`.
    pub fn decide(&self, code: &str, allow: bool) -> Result<String, String> {
        let mut joins = lock(&self.joins);
        let j = joins
            .get_mut(code)
            .filter(|j| !j.over() && j.allowed.is_none())
            .ok_or("This request ran out. Run fleetos login on that computer again.")?;
        j.allowed = Some(allow);
        j.at = Instant::now();
        let name = j.name.clone();
        drop(joins);
        self.decided.notify_waiters();
        Ok(name)
    }

    /// What was decided on the computer with `code`, waiting up to `within` for it. A yes is
    /// given once, to the one with the secret.
    pub async fn answer(&self, code: &str, secret: &str, within: Duration) -> Answer {
        let until = tokio::time::Instant::now() + within;
        loop {
            let decided = self.decided.notified();
            tokio::pin!(decided);
            decided.as_mut().enable();
            {
                let mut joins = lock(&self.joins);
                let Some(j) = joins
                    .get(code)
                    .filter(|j| !j.over() && crate::web::same(&j.challenge, &hash(secret)))
                else {
                    return Answer::No("this request ran out: run fleetos login again");
                };
                match j.allowed {
                    None => {}
                    Some(false) => {
                        joins.remove(code);
                        return Answer::No("it was refused on the page");
                    }
                    Some(true) => {
                        if let Some(j) = joins.remove(code) {
                            return Answer::Joined { name: j.name, fingerprint: j.fingerprint };
                        }
                    }
                }
            }
            if tokio::time::timeout_at(until, decided).await.is_err() {
                return Answer::Waiting;
            }
        }
    }
}

/// `Feryadis-MacBook-Pro-3` as a host label: lowercase letters, digits and `-`.
pub fn label_of(name: &str) -> String {
    let l: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' })
        .take(28)
        .collect();
    let l = l.trim_matches('-').to_owned();
    // An agent kind is no host label: `pi@@pi` could not be told apart.
    if l.is_empty() || l.parse::<fleetos_proto::AgentKind>().is_ok() {
        return format!("{l}-computer").trim_start_matches('-').to_owned();
    }
    l
}

/// A label for the host with this certificate among the `hosts` paired here: the one it has, or
/// a free one like `name`.
pub fn label_for(hosts: &Value, fingerprint: &str, name: &str) -> String {
    let all = hosts["hosts"].as_array().cloned().unwrap_or_default();
    if let Some(l) = all.iter().find(|h| h["fingerprint"] == json!(fingerprint)) {
        return l["label"].as_str().unwrap_or_default().to_owned();
    }
    let base = label_of(name);
    crate::web::free(&base, |n| all.iter().any(|h| h["label"] == json!(n)))
}

/// `fleetos login <url>`: let the owner signed in at `url` see and control this computer.
pub async fn login(client: &Client, url: &str, open: bool) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    let url = if url.contains("://") { url.to_owned() } else { format!("https://{url}") };
    let local = ["http://localhost", "http://127.0.0.1"].iter().any(|l| url.starts_with(l));
    if !url.starts_with("https://") && !local {
        return Err(format!("{url} is not https, so the answer could be another's"));
    }
    let call = |method: &'static str, params: Value| async move {
        client.call(method, params).await.map_err(|e| e.to_string())
    };
    // Before the person is asked to allow it: the last step is refused to an agent. A worker is
    // refused already here.
    let me = client.call("standalone", json!({ "as": "human" })).await;
    let agent = match me {
        Ok(v) => v["human"] == json!(false),
        Err(ClientError::Rpc(e)) if e.reason() == Some("not_this_caller") => true,
        Err(e) => return Err(e.to_string()),
    };
    if agent {
        return Err(format!(
            "only you may join this computer to a server, and this runs inside an agent's session.\n\
             Open a terminal of your own and run there: fleetos login {url}"
        ));
    }
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|e| e.to_string())?;
    let post = |path: &'static str, body: Value| {
        let sent = http.post(format!("{url}{path}")).json(&body).send();
        async move {
            let res = sent.await.map_err(|e| format!("cannot reach the server: {e}"))?;
            let ok = res.status().is_success();
            let got: Value = res
                .json()
                .await
                .map_err(|_| "the answer is not FleetOS's: is this the address of its page?".to_owned())?;
            if ok { Ok(got) } else { Err(got["error"].as_str().unwrap_or("refused").to_owned()) }
        }
    };

    let hosts = call("hosts", json!({})).await?;
    let secret = crate::web::new_token()?;
    let asked = post(
        "/join/start",
        json!({ "name": crate::top::hostname(), "fingerprint": hosts["fingerprint"],
            "challenge": hash(&secret) }),
    )
    .await?;
    let code = asked["code"].as_str().ok_or("the server gave no code")?.to_owned();
    let page = format!("{url}/join?code={code}");
    println!("Allow this computer on {page}");
    println!("The page must show the code {code}. Waiting for your answer...");
    if open {
        crate::web::open_browser(&page);
    }
    let got = loop {
        // The server holds this call until the answer is there.
        let got = post("/join/wait", json!({ "code": code, "secret": secret })).await?;
        if got["state"] == json!("joined") {
            break got;
        }
    };
    let field = |k: &str| got[k].as_str().map(str::to_owned).ok_or(format!("the server gave no {k}"));
    let (name, fingerprint, addr) = (field("name")?, field("fingerprint")?, field("addr")?);
    let label = label_for(&hosts, &fingerprint, &name);
    // From before the pairing, so its connection is not missed.
    let since = call("events", json!({ "kinds": ["computer_online"], "timeout_s": 0 })).await?;
    call("standalone", json!({ "as": "human", "on": false })).await?;
    call("pair", json!({ "label": label, "fingerprint": fingerprint, "addr": addr, "link": "owner" }))
        .await?;
    let wait = json!({ "since": since["cursor"], "worker": label, "kinds": ["computer_online"], "timeout_s": 20 });
    let online = call("events", wait).await?;
    if online["events"].as_array().is_none_or(Vec::is_empty) {
        return Err(format!(
            "joined, but {addr} does not answer yet: check that its UDP port is open. \
             This computer keeps trying; fleetos hosts shows when it is connected."
        ));
    }
    Ok(format!(
        "Joined. {url} shows this computer and may control it.\n\
         Pause that with fleetos standalone, end it with fleetos logout."
    ))
}

/// `fleetos logout`: this computer leaves the server it joined.
pub async fn logout(client: &Client, server: Option<&str>) -> Result<String, String> {
    let hosts = client.call("hosts", json!({})).await.map_err(|e| e.to_string())?;
    let all: Vec<&str> = hosts["hosts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|h| h["link"] == json!("owner"))
        .filter_map(|h| h["label"].as_str())
        .collect();
    let label = match (server, all.as_slice()) {
        (Some(s), _) if all.contains(&s) => s,
        (Some(s), _) => return Err(format!("this computer did not join {s}")),
        (None, [one]) => one,
        (None, []) => return Err("this computer joined no server".into()),
        (None, _) => return Err(format!("say which one to leave: {}", all.join(", "))),
    };
    let got = client.call("leave", json!({ "label": label })).await.map_err(|e| e.to_string())?;
    Ok(if got["told"] == json!(true) {
        format!("Left {label}. It cannot control this computer any more.")
    } else {
        format!(
            "Left {label}. It cannot control this computer any more. It could not be reached, so its \
             page still lists this computer: remove it there under Computers."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login() -> Login {
        Login::new(LoginConfig { url: "https://f.example.com".into(), ..LoginConfig::default() }).expect("login")
    }

    // spec: console-access.AC-009
    #[tokio::test]
    async fn an_approved_computer_joins_once_with_its_own_secret() {
        let l = login();
        let print = hash("a certificate");
        let soon = Duration::from_millis(10);
        let ask = || l.ask("laptop", &print, &hash("secret")).expect("a code");
        let code = ask();
        assert_eq!(l.asking(&code).as_deref(), Some("laptop"));
        assert!(matches!(l.answer(&code, "secret", soon).await, Answer::Waiting));
        l.decide(&code, true).expect("allowed");
        assert!(l.decide(&code, true).is_err(), "decided once");
        assert!(matches!(l.answer(&code, "another", soon).await, Answer::No(_)));
        let Answer::Joined { fingerprint, .. } = l.answer(&code, "secret", soon).await else {
            panic!("not joined");
        };
        assert_eq!(fingerprint, print);
        assert!(matches!(l.answer(&code, "secret", soon).await, Answer::No(_)), "used twice");

        let late = ask();
        l.decide(&late, true).expect("allowed");
        if let Some(j) = lock(&l.joins).get_mut(&late) {
            j.at = Instant::now().checked_sub(TAKE_WITHIN + Duration::from_secs(1)).expect("earlier");
        }
        assert!(matches!(l.answer(&late, "secret", soon).await, Answer::No(_)), "after 2 minutes");

        let no = ask();
        l.decide(&no, false).expect("refused");
        assert!(matches!(l.answer(&no, "secret", soon).await, Answer::No(_)));
        assert!(l.ask("laptop\n", &print, &hash("s")).is_err() && l.ask("laptop", "xx", &hash("s")).is_err());
    }

    #[test]
    fn a_sign_in_goes_back_only_to_this_page() {
        assert_eq!(own_path("/join?code=AB12-CD34"), "/join?code=AB12-CD34");
        for other in ["https://evil.example", "//evil.example", "/\\evil.example", "", "/a\r\nx"] {
            assert_eq!(own_path(other), "/", "{other:?}");
        }
    }

    #[test]
    fn a_computer_gets_a_free_label_and_keeps_the_one_it_has() {
        let hosts = json!({ "hosts": [{ "label": "macbook-pro", "fingerprint": "aa" }] });
        assert_eq!(label_for(&hosts, "aa", "Other"), "macbook-pro");
        assert_eq!(label_for(&hosts, "bb", "MacBook.Pro"), "macbook-pro-2");
        assert_eq!(label_of("Pi"), "pi-computer");
        assert_eq!(label_of("..."), "computer");
    }
}
