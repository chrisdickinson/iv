//! A stand-in for a login provider: an issuer that signs whatever it's asked to.

use std::sync::{Arc, Mutex};

use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Json;
use axum::routing::get;
use axum::{Router, serve};
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use tokio::net::TcpListener;

/// An issuer on this machine, with its path as Cognito's has one.
pub struct Issuer {
    pub url: String,
    signer: Mutex<Signer>,
    served: Served,
}

struct Signer {
    id: String,
    key: EncodingKey,
}

/// What it publishes, and how many times it's been asked for its keys.
type Served = Arc<Mutex<(JwkSet, usize, bool)>>;

impl Signer {
    fn generate(id: &str) -> Self {
        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).expect("a key");
        let der = pair.to_pkcs8v1().expect("it's exported");
        Self {
            id: id.to_owned(),
            key: EncodingKey::from_ec_der(der.as_ref()),
        }
    }

    fn published(&self) -> Jwk {
        let mut key = Jwk::from_encoding_key(&self.key, Algorithm::ES256).expect("its public half");
        key.common.key_id = Some(self.id.clone());
        key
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
        });
        let keys = async |State(served): State<Served>| {
            let mut served = served.lock().expect("unpoisoned");
            served.1 += 1;
            match served.2 {
                true => Ok(Json(served.0.clone())),
                false => Err(StatusCode::BAD_GATEWAY),
            }
        };
        let router = Router::new()
            .route(
                "/pool/.well-known/openid-configuration",
                get(async move || Json(metadata)),
            )
            .route("/pool/keys", get(keys))
            .with_state(served.clone());
        tokio::spawn(async move { serve(listener, router).await });
        Self {
            url,
            signer: Mutex::new(signer),
            served,
        }
    }

    /// Signs `claims`, whatever they say.
    pub fn sign(&self, claims: &Value) -> String {
        let signer = self.signer.lock().expect("unpoisoned");
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(signer.id.clone());
        jsonwebtoken::encode(&header, claims, &signer.key).expect("it's signed")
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
