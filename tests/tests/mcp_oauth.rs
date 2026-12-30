//! OAuth with a scripted authorization server, through a browser that
//! follows the authorization redirect itself.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use iv_tests::mcp::{MockServer, OAuthLog, serve_oauth};
use iv_tests::scratch;
use ivagent::mcp::oauth::{Browser, OAuth};
use ivagent::mcp::{Auth, McpServer, Transport};
use ivagent::{Remote, Scope};
use serde_json::json;

/// Approves every authorization, following the redirect back to iv.
#[derive(Debug, Default)]
struct Approve {
    opened: AtomicUsize,
}

#[async_trait]
impl Browser for Approve {
    async fn open(&self, url: &str) -> anyhow::Result<()> {
        self.opened.fetch_add(1, Ordering::Relaxed);
        let url = url.to_owned();
        // The redirect lands on iv's listener, which only answers once the
        // caller awaits it, so the visit runs alongside.
        tokio::spawn(async move {
            let response = reqwest::get(&url).await.expect("the visit completes");
            assert!(response.status().is_success(), "{}", response.status());
        });
        Ok(())
    }
}

#[tokio::test]
async fn test_oauth_registers_authorizes_and_reuses_the_grant() {
    let store = scratch("oauth-reuse");
    let log = Arc::new(Mutex::new(OAuthLog::default()));
    let address = serve_oauth(
        MockServer {
            tools: vec![json!({"name": "echo", "inputSchema": {"type": "object"}})],
            drift: Vec::new(),
        },
        log.clone(),
    );
    let transport = Transport::Http {
        url: format!("http://{address}/mcp"),
        auth: Auth::OAuth(OAuth {
            store: Some(store.clone()),
            ..OAuth::default()
        }),
    };
    let browser = Arc::new(Approve::default());
    let server = McpServer::new(transport.clone()).with_browser(browser.clone());

    let connection = server.connect(&Scope::Runner).await.unwrap();
    let tools = connection.tools().await.unwrap();
    assert_eq!(tools[0].name, "echo");
    assert_eq!(
        connection.call("echo", json!({"n": 1})).await.unwrap(),
        json!({"text": r#"{"n":1}"#})
    );
    {
        let log = log.lock().unwrap();
        assert_eq!(log.registrations.len(), 1);
        assert!(log.registrations[0].starts_with("http://127.0.0.1:"));
        // The resource metadata's `scopes_supported`, with no challenge scope.
        assert_eq!(log.authorizations, [Some("tools".to_owned())]);
    }

    // A new server, as in a later run, uses the saved grant.
    let later = McpServer::new(transport).with_browser(browser.clone());
    let connection = later.connect(&Scope::Runner).await.unwrap();
    assert_eq!(connection.tools().await.unwrap().len(), 1);
    assert_eq!(browser.opened.load(Ordering::Relaxed), 1);
    assert_eq!(log.lock().unwrap().authorizations.len(), 1);
}

#[tokio::test]
async fn test_oauth_refreshes_expired_tokens() {
    let store = scratch("oauth-refresh");
    let log = Arc::new(Mutex::new(OAuthLog {
        expires_in: Some(0),
        ..OAuthLog::default()
    }));
    let address = serve_oauth(
        MockServer {
            tools: vec![json!({"name": "echo", "inputSchema": {"type": "object"}})],
            drift: Vec::new(),
        },
        log.clone(),
    );
    let browser = Arc::new(Approve::default());
    let server = McpServer::new(Transport::Http {
        url: format!("http://{address}/mcp"),
        auth: Auth::OAuth(OAuth {
            store: Some(store),
            ..OAuth::default()
        }),
    })
    .with_browser(browser.clone());

    let connection = server.connect(&Scope::Runner).await.unwrap();
    // Each request after the first finds the token expired and refreshes.
    connection.tools().await.unwrap();
    connection.call("echo", json!({})).await.unwrap();
    assert_eq!(browser.opened.load(Ordering::Relaxed), 1);
    assert!(log.lock().unwrap().refreshes >= 2);
}

#[tokio::test]
async fn test_oauth_steps_up_on_insufficient_scope() {
    let store = scratch("oauth-step-up");
    let log = Arc::new(Mutex::new(OAuthLog {
        call_scope: Some("write".to_owned()),
        ..OAuthLog::default()
    }));
    let address = serve_oauth(
        MockServer {
            tools: vec![json!({"name": "echo", "inputSchema": {"type": "object"}})],
            drift: Vec::new(),
        },
        log.clone(),
    );
    let browser = Arc::new(Approve::default());
    let server = McpServer::new(Transport::Http {
        url: format!("http://{address}/mcp"),
        auth: Auth::OAuth(OAuth {
            store: Some(store),
            ..OAuth::default()
        }),
    })
    .with_browser(browser.clone());

    let connection = server.connect(&Scope::Runner).await.unwrap();
    connection.tools().await.unwrap();
    connection.call("echo", json!({})).await.unwrap();
    let log = log.lock().unwrap();
    // The step-up asks for what was granted and what the challenge needs,
    // and reuses the registered client.
    assert_eq!(
        log.authorizations,
        [Some("tools".to_owned()), Some("tools write".to_owned())]
    );
    assert_eq!(log.registrations.len(), 1);
}

#[tokio::test]
async fn test_oauth_keeps_each_owners_grant_apart() {
    let store = scratch("oauth-owners");
    let log = Arc::new(Mutex::new(OAuthLog::default()));
    let address = serve_oauth(
        MockServer {
            tools: vec![json!({"name": "echo", "inputSchema": {"type": "object"}})],
            drift: Vec::new(),
        },
        log.clone(),
    );
    let browser = Arc::new(Approve::default());
    let server = McpServer::new(Transport::Http {
        url: format!("http://{address}/mcp"),
        auth: Auth::OAuth(OAuth {
            store: Some(store),
            ..OAuth::default()
        }),
    })
    .with_browser(browser.clone());
    let opened = async |scope: Scope| {
        server.connect(&scope).await.unwrap();
        browser.opened.load(Ordering::Relaxed)
    };
    assert_eq!(opened(Scope::Runner).await, 1);
    // Whoever runs the harness granted the runner's.
    assert_eq!(opened(Scope::Owner(ivcore::Principal::local())).await, 1);
    assert_eq!(opened(Scope::Owner("ada".into())).await, 2);
    assert_eq!(opened(Scope::Owner("bo".into())).await, 3);
    assert_eq!(opened(Scope::Owner("ada".into())).await, 3);
}
