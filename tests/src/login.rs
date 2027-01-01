//! A stand-in for a login provider: an issuer that signs whatever it's asked to,
//! and logs in one person, whoever asks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use axum::extract::{Form, Query, State};
use axum::http::StatusCode;
use axum::response::{Json, Redirect};
use axum::routing::{get, post};
use axum::{Router, serve};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use ivagent::mcp::oauth::Browser;
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

/// An issuer on this machine, with its path as Cognito's has one.
pub struct Issuer {
    pub url: String,
    signer: Arc<Mutex<Signer>>,
    served: Served,
    pub logins: Arc<Mutex<Logins>>,
}

struct Signer {
    id: String,
    key: EncodingKey,
}

/// What it publishes, how many times it's been asked for its keys, and whether
/// it answers.
type Served = Arc<Mutex<(JwkSet, usize, bool)>>;

/// Who logs in, and what's come of it.
#[derive(Debug)]
pub struct Logins {
    pub subject: String,
    /// How long each token lasts, in seconds.
    pub lasts: i64,
    /// How many times someone's logged in with a browser.
    pub made: usize,
    pub refreshes: usize,
    /// Each code or refresh token, which is good once, and what for.
    good: HashMap<String, Good>,
}

#[derive(Clone, Debug)]
struct Good {
    resource: String,
    /// The PKCE challenge, for a code.
    challenge: Option<String>,
}

/// What ivcli is registered as.
pub const CLIENT: &str = "ivcli-id";

impl Signer {
    fn generate(id: &str) -> Self {
        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).expect("a key");
        let der = pair.to_pkcs8v1().expect("it's exported");
        Self {
            id: id.to_owned(),
            key: EncodingKey::from_ec_der(der.as_ref()),
        }
    }

    fn sign(&self, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.id.clone());
        jsonwebtoken::encode(&header, claims, &self.key).expect("it's signed")
    }

    fn published(&self) -> Jwk {
        let mut key = Jwk::from_encoding_key(&self.key, Algorithm::ES256).expect("its public half");
        key.common.key_id = Some(self.id.clone());
        key
    }
}

/// A browser that whoever's logging in approves in, and follows back to iv.
#[derive(Debug)]
pub struct Approving;

#[async_trait]
impl Browser for Approving {
    async fn open(&self, url: &str) -> anyhow::Result<()> {
        let url = url.to_owned();
        // iv only answers once it's done opening this.
        tokio::spawn(async move {
            let response = reqwest::get(&url).await.expect("the visit completes");
            assert!(response.status().is_success(), "{}", response.status());
        });
        Ok(())
    }
}

impl Issuer {
    pub async fn start() -> Self {
        let signer = Signer::generate("first");
        let keys = JwkSet {
            keys: vec![signer.published()],
        };
        let served: Served = Arc::new(Mutex::new((keys, 0, true)));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = listener.local_addr().expect("it's bound");
        let url = format!("http://{address}/pool");
        let metadata = json!({
            "issuer": url,
            "authorization_endpoint": format!("{url}/authorize"),
            "token_endpoint": format!("{url}/token"),
            "jwks_uri": format!("{url}/keys"),
            "code_challenge_methods_supported": ["S256"],
        });
        let keys = async |State(served): State<Served>| {
            let mut served = served.lock().expect("unpoisoned");
            served.1 += 1;
            match served.2 {
                true => Ok(Json(served.0.clone())),
                false => Err(StatusCode::BAD_GATEWAY),
            }
        };
        let signer = Arc::new(Mutex::new(signer));
        let logins = Arc::new(Mutex::new(Logins {
            subject: "ana".to_owned(),
            lasts: 3600,
            made: 0,
            refreshes: 0,
            good: HashMap::new(),
        }));
        let authorizing = logins.clone();
        let authorize = async move |Query(query): Query<HashMap<String, String>>| {
            assert_eq!(query["client_id"], CLIENT);
            assert_eq!(query["code_challenge_method"], "S256");
            let mut logins = authorizing.lock().expect("unpoisoned");
            logins.made += 1;
            let code = format!("code-{}", logins.made);
            let good = Good {
                resource: query["resource"].clone(),
                challenge: Some(query["code_challenge"].clone()),
            };
            logins.good.insert(code.clone(), good);
            let (to, state) = (&query["redirect_uri"], &query["state"]);
            Redirect::to(&format!("{to}?code={code}&state={state}"))
        };
        let (issuing, signing, issuer) = (logins.clone(), signer.clone(), url.clone());
        let token = async move |Form(form): Form<HashMap<String, String>>| {
            let mut logins = issuing.lock().expect("unpoisoned");
            let code = form.get("code").or(form.get("refresh_token"));
            let good = code.and_then(|code| logins.good.remove(code));
            let good = good.ok_or(StatusCode::BAD_REQUEST)?;
            match &good.challenge {
                Some(challenge) => {
                    let verifier = Sha256::digest(form["code_verifier"].as_bytes());
                    assert_eq!(*challenge, URL_SAFE_NO_PAD.encode(verifier));
                }
                None => logins.refreshes += 1,
            }
            assert_eq!(form["resource"], good.resource);
            let refresh = format!("refresh-{}-{}", logins.made, logins.refreshes);
            let claims = json!({
                "iss": issuer,
                "sub": logins.subject,
                "aud": good.resource,
                "exp": Utc::now().timestamp() + logins.lasts,
            });
            let access = signing.lock().expect("unpoisoned").sign(&claims);
            let expires_in = logins.lasts.max(0);
            let next = Good {
                challenge: None,
                ..good
            };
            logins.good.insert(refresh.clone(), next);
            Ok::<_, StatusCode>(Json(json!({
                "access_token": access,
                "refresh_token": refresh,
                "token_type": "Bearer",
                "expires_in": expires_in,
            })))
        };
        let router = Router::new()
            .route("/pool/authorize", get(authorize))
            .route("/pool/token", post(token))
            .route(
                "/pool/.well-known/openid-configuration",
                get(async move || Json(metadata)),
            )
            .route("/pool/keys", get(keys))
            .with_state(served.clone());
        tokio::spawn(async move { serve(listener, router).await });
        Self {
            url,
            signer,
            served,
            logins,
        }
    }

    /// Signs `claims`, whatever they say.
    pub fn sign(&self, claims: &Value) -> String {
        self.signer.lock().expect("unpoisoned").sign(claims)
    }

    /// Starts signing with a new key, named `id`, and publishes only that one if
    /// it's to be `published`.
    pub fn rotate(&self, id: &str, published: bool) {
        let signer = Signer::generate(id);
        if published {
            self.served.lock().expect("unpoisoned").0.keys = vec![signer.published()];
        }
        *self.signer.lock().expect("unpoisoned") = signer;
    }

    /// Stops, or starts again, answering requests for its keys.
    pub fn answer(&self, answering: bool) {
        self.served.lock().expect("unpoisoned").2 = answering;
    }

    /// Returns how many times it's been asked for its keys.
    pub fn asked(&self) -> usize {
        self.served.lock().expect("unpoisoned").1
    }
}
