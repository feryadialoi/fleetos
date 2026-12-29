//! A stand-in for Google's sign-in: discovery, keys, the consent page and the token endpoint. The
//! signatures are real, so the page validates them as it does Google's. From MemoryOS's tests.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use chrono::{Duration, Utc};
use openidconnect::core::{
    CoreIdToken, CoreIdTokenClaims, CoreJsonWebKeySet, CoreJwsSigningAlgorithm,
    CoreRsaPrivateSigningKey,
};
use openidconnect::{
    Audience, EmptyAdditionalClaims, EndUserEmail, EndUserName, IssuerUrl, JsonWebKeyId, Nonce, PkceCodeChallenge,
    PkceCodeVerifier, PrivateSigningKey, StandardClaims, SubjectIdentifier,
};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use serde_json::{json, Value};
use tokio::net::TcpListener;

pub const CLIENT_ID: &str = "stub-client";
pub const CLIENT_SECRET: &str = "stub-secret";
/// Small, because it signs only here and a debug build makes larger keys slowly.
const KEY_BITS: usize = 1024;

#[derive(Clone, Debug)]
pub struct Person {
    pub subject: String,
    pub email: String,
    pub verified: bool,
    pub name: String,
}

impl Person {
    pub fn named(name: &str) -> Self {
        Self {
            subject: format!("google-{}", name.to_lowercase()),
            email: format!("{}@example.com", name.to_lowercase()),
            verified: true,
            name: name.to_owned(),
        }
    }
}

/// What is wrong with the ID token.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flaw {
    None,
    Nonce,
    Audience,
    Issuer,
    Signature,
    Expired,
}

struct Grant {
    person: Person,
    flaw: Flaw,
    nonce: String,
    challenge: String,
}

#[derive(Clone)]
pub struct GoogleStub {
    pub url: String,
    grants: Arc<Mutex<HashMap<String, Grant>>>,
}

fn signing_key(which: usize) -> CoreRsaPrivateSigningKey {
    static PEMS: OnceLock<[String; 2]> = OnceLock::new();
    let pems = PEMS.get_or_init(|| {
        [(); 2].map(|()| {
            rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, KEY_BITS)
                .expect("key")
                .to_pkcs1_pem(LineEnding::LF)
                .expect("pem")
                .to_string()
        })
    });
    CoreRsaPrivateSigningKey::from_pem(&pems[which], Some(JsonWebKeyId::new("stub".into())))
        .expect("signing key")
}

impl GoogleStub {
    pub async fn start(address: &str) -> Self {
        let listener = TcpListener::bind(address).await.expect("bind");
        let stub = Self {
            url: format!("http://{}", listener.local_addr().expect("address")),
            grants: Arc::default(),
        };
        let router = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/keys", get(keys))
            .route("/authorize", get(consent))
            .route("/token", post(token))
            .with_state(stub.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        stub
    }

    /// The person agrees at Google. Returns the `code` and `state` Google sends the browser back with.
    pub fn agree(&self, authorization_url: &str, person: &Person, flaw: Flaw) -> (String, String) {
        let url = reqwest::Url::parse(authorization_url).expect("authorization URL");
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        self.grant(&query, person.clone(), flaw)
    }

    fn grant(
        &self,
        query: &HashMap<String, String>,
        person: Person,
        flaw: Flaw,
    ) -> (String, String) {
        assert_eq!(query["client_id"], CLIENT_ID);
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["code_challenge_method"], "S256");
        let code = uuid::Uuid::now_v7().to_string();
        let grant = Grant {
            person,
            flaw,
            nonce: query["nonce"].clone(),
            challenge: query["code_challenge"].clone(),
        };
        self.grants
            .lock()
            .expect("grants")
            .insert(code.clone(), grant);
        (code, query["state"].clone())
    }

    fn id_token(&self, grant: &Grant) -> String {
        let instead = |flaw: Flaw, wrong: &str, right: &str| {
            if grant.flaw == flaw { wrong } else { right }.to_owned()
        };
        let person = &grant.person;
        let issued = match grant.flaw {
            Flaw::Expired => Utc::now() - Duration::hours(2),
            _ => Utc::now(),
        };
        let standard = StandardClaims::new(SubjectIdentifier::new(person.subject.clone()))
            .set_email(Some(EndUserEmail::new(person.email.clone())))
            .set_email_verified(Some(person.verified))
            .set_name(Some(EndUserName::new(person.name.clone()).into()));
        let claims = CoreIdTokenClaims::new(
            IssuerUrl::new(instead(Flaw::Issuer, "https://evil.example", &self.url))
                .expect("issuer"),
            vec![Audience::new(instead(
                Flaw::Audience,
                "another-client",
                CLIENT_ID,
            ))],
            issued + Duration::hours(1),
            issued,
            standard,
            EmptyAdditionalClaims {},
        )
        .set_nonce(Some(Nonce::new(instead(
            Flaw::Nonce,
            "other",
            &grant.nonce,
        ))));
        CoreIdToken::new(
            claims,
            &signing_key(usize::from(grant.flaw == Flaw::Signature)),
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            None,
            None,
        )
        .expect("sign")
        .to_string()
    }
}

async fn discovery(State(stub): State<GoogleStub>) -> Json<Value> {
    let url = &stub.url;
    Json(json!({
        "issuer": url,
        "authorization_endpoint": format!("{url}/authorize"),
        "token_endpoint": format!("{url}/token"),
        "jwks_uri": format!("{url}/keys"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
    }))
}

async fn keys() -> Json<CoreJsonWebKeySet> {
    Json(CoreJsonWebKeySet::new(vec![
        signing_key(0).as_verification_key()
    ]))
}

/// For trying sign-in by hand: a page to pick who signs in.
async fn consent(
    State(stub): State<GoogleStub>,
    Query(mut query): Query<HashMap<String, String>>,
) -> Response {
    let Some(name) = query.remove("person") else {
        let mut page = String::from("<h1>Not Google: a test stand-in</h1>");
        for name in ["Ada", "Bea", "Eve"] {
            let mut link = reqwest::Url::parse(&format!("{}/authorize", stub.url)).expect("url");
            link.query_pairs_mut()
                .extend_pairs(&query)
                .append_pair("person", name);
            let link = link.as_str().replace('&', "&amp;");
            page += &format!("<p><a href=\"{link}\">{name}</a></p>");
        }
        return Html(page).into_response();
    };
    let (code, state) = stub.grant(&query, Person::named(&name), Flaw::None);
    let mut back = reqwest::Url::parse(&query["redirect_uri"]).expect("redirect");
    back.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &state);
    Redirect::to(back.as_str()).into_response()
}

async fn token(
    State(stub): State<GoogleStub>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let grant = stub.grants.lock().expect("grants").remove(&form["code"]);
    match grant {
        Some(grant) if PkceCodeChallenge::from_code_verifier_sha256(&PkceCodeVerifier::new(form["code_verifier"].clone())).as_str() == grant.challenge => Json(json!({
            "access_token": "unused",
            "token_type": "Bearer",
            "expires_in": 3600,
            "id_token": stub.id_token(&grant),
        }))
        .into_response(),
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response(),
    }
}
