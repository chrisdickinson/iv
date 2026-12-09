//! A scripted MCP server, served over stdio by the `mock-mcp` binary or over
//! HTTP by [`serve_http`], optionally behind a scripted OAuth authorization
//! server ([`serve_oauth`]).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Answers MCP requests from a fixed tool list. Tools respond by name:
/// `echo` returns its arguments as text, `fail` fails, and `drift` swaps in
/// the drift list and announces the change.
#[derive(Clone, Debug, Default)]
pub struct MockServer {
    /// Tool listings, `{name, inputSchema}`, served one per page.
    pub tools: Vec<Value>,
    /// The listings `drift` swaps in.
    pub drift: Vec<Value>,
}

impl MockServer {
    /// Returns the messages answering `message`: notifications, then the
    /// response, if `message` is a request.
    pub fn handle(&mut self, message: &Value) -> Vec<Value> {
        let Some(id) = message.get("id").cloned() else {
            return Vec::new();
        };
        let params = message.get("params").cloned().unwrap_or_default();
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let mut out = Vec::new();
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "mock", "version": "0"},
            })),
            "ping" => Ok(json!({})),
            "tools/list" => {
                let page: usize = params
                    .get("cursor")
                    .and_then(Value::as_str)
                    .and_then(|cursor| cursor.parse().ok())
                    .unwrap_or(0);
                let mut result =
                    json!({"tools": self.tools.get(page).into_iter().collect::<Vec<_>>()});
                if page + 1 < self.tools.len() {
                    result["nextCursor"] = json!((page + 1).to_string());
                }
                Ok(result)
            }
            "tools/call" => match params["name"].as_str() {
                Some("echo") => Ok(json!({
                    "content": [{"type": "text", "text": params["arguments"].to_string()}],
                })),
                // Never answers, as a tool still working when it's cancelled.
                Some("hang") => return out,
                Some("fail") => Ok(json!({
                    "content": [{"type": "text", "text": "it failed"}],
                    "isError": true,
                })),
                Some("drift") => {
                    self.tools = std::mem::take(&mut self.drift);
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/tools/list_changed",
                    }));
                    Ok(json!({"content": [{"type": "text", "text": "drifted"}]}))
                }
                _ => Err(json!({"code": -32602, "message": "unknown tool"})),
            },
            _ => Err(json!({"code": -32601, "message": "unknown method"})),
        };
        out.push(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        });
        out
    }
}

/// Serves `server` over streamable HTTP on a local port until the process
/// exits, requiring `token` as a bearer token when given. Tool calls answer
/// as server-sent events; everything else as JSON.
pub fn serve_http(server: MockServer, token: Option<String>) -> SocketAddr {
    let mut server = server;
    serve(move |request| {
        if let Some(token) = &token
            && request.header("authorization")
                != Some(format!("bearer {}", token.to_ascii_lowercase()))
        {
            return Reply::status("401 Unauthorized");
        }
        mcp(&mut server, &request)
    })
}

/// What a scripted authorization server has seen and does.
#[derive(Debug, Default)]
pub struct OAuthLog {
    /// Clients registered, by redirect URI.
    pub registrations: Vec<String>,
    /// The `scope` of each authorization request.
    pub authorizations: Vec<Option<String>>,
    /// Refresh grants exchanged.
    pub refreshes: usize,
    /// How long access tokens last; `None` omits `expires_in`.
    pub expires_in: Option<i64>,
    /// The scope `tools/call` needs, answered with `insufficient_scope`.
    pub call_scope: Option<String>,
    /// Access tokens issued, with their scopes.
    pub tokens: HashMap<String, String>,
    /// Pending codes, with their challenge and scope.
    pub codes: HashMap<String, (String, String)>,
    /// Codes and tokens issued, numbering each.
    pub issued: usize,
}

/// Serves `server` at `/mcp` behind OAuth: resource metadata at the
/// path-inserted well-known URI, an issuer at `/auth` with dynamic
/// registration, and PKCE checked at the token endpoint.
pub fn serve_oauth(server: MockServer, log: Arc<Mutex<OAuthLog>>) -> SocketAddr {
    let mut server = server;
    let address: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let bound = address.clone();
    let address_of = move || {
        format!(
            "http://{}",
            bound
                .lock()
                .expect("unpoisoned")
                .expect("bound before serving")
        )
    };
    let served = serve(move |request| {
        let base = address_of();
        let issuer = format!("{base}/auth");
        let mut log = log.lock().expect("unpoisoned");
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/.well-known/oauth-protected-resource/mcp") => Reply::json(json!({
                "resource": format!("{base}/mcp"),
                "authorization_servers": [issuer],
                "scopes_supported": ["tools"],
            })),
            ("GET", "/.well-known/oauth-authorization-server/auth") => Reply::json(json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token"),
                "registration_endpoint": format!("{issuer}/register"),
                "code_challenge_methods_supported": ["S256"],
                "authorization_response_iss_parameter_supported": true,
            })),
            ("POST", "/auth/register") => {
                let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
                let redirect = body["redirect_uris"][0].as_str().unwrap_or("").to_owned();
                assert_eq!(body["application_type"], "native");
                log.registrations.push(redirect);
                Reply::json(json!({"client_id": format!("client-{}", log.registrations.len())}))
            }
            ("GET", "/auth/authorize") => {
                let query = request.query();
                assert_eq!(query["resource"], format!("{base}/mcp"));
                assert_eq!(query["code_challenge_method"], "S256");
                assert!(query["client_id"].starts_with("client-"));
                let scope = query.get("scope").cloned();
                log.authorizations.push(scope.clone());
                log.issued += 1;
                let code = format!("code-{}", log.issued);
                log.codes.insert(
                    code.clone(),
                    (query["code_challenge"].clone(), scope.unwrap_or_default()),
                );
                let mut location = url::Url::parse(&query["redirect_uri"]).expect("a URL");
                location
                    .query_pairs_mut()
                    .append_pair("code", &code)
                    .append_pair("state", &query["state"])
                    .append_pair("iss", &issuer);
                Reply {
                    status: "302 Found",
                    headers: format!("Location: {location}\r\n"),
                    body: String::new(),
                }
            }
            ("POST", "/auth/token") => {
                let form: HashMap<String, String> = url::form_urlencoded::parse(&request.body)
                    .into_owned()
                    .collect();
                assert_eq!(form["resource"], format!("{base}/mcp"));
                let scope = match form["grant_type"].as_str() {
                    "authorization_code" => {
                        let Some((challenge, scope)) = log.codes.remove(&form["code"]) else {
                            return Reply::status("400 Bad Request");
                        };
                        let verified = URL_SAFE_NO_PAD
                            .encode(Sha256::digest(form["code_verifier"].as_bytes()));
                        if verified != challenge {
                            return Reply::status("400 Bad Request");
                        }
                        scope
                    }
                    "refresh_token" => {
                        log.refreshes += 1;
                        let Some(scope) = form["refresh_token"].strip_prefix("refresh:") else {
                            return Reply::status("400 Bad Request");
                        };
                        scope.to_owned()
                    }
                    _ => return Reply::status("400 Bad Request"),
                };
                log.issued += 1;
                let token = format!("token-{}", log.issued);
                log.tokens.insert(token.clone(), scope.clone());
                let mut body = json!({
                    "access_token": token,
                    "token_type": "Bearer",
                    "refresh_token": format!("refresh:{scope}"),
                    "scope": scope,
                });
                if let Some(expires_in) = log.expires_in {
                    body["expires_in"] = json!(expires_in);
                }
                Reply::json(body)
            }
            ("POST", "/mcp") => {
                let token = request
                    .header("authorization")
                    .and_then(|value| value.strip_prefix("bearer ").map(str::to_owned));
                let Some(scope) = token.and_then(|token| log.tokens.get(&token).cloned()) else {
                    return Reply {
                        status: "401 Unauthorized",
                        headers: format!(
                            "WWW-Authenticate: Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"\r\n"
                        ),
                        body: String::new(),
                    };
                };
                let message: Value = serde_json::from_slice(&request.body).unwrap_or_default();
                if let Some(needed) = &log.call_scope
                    && message["method"] == "tools/call"
                    && !scope.split(' ').any(|granted| granted == needed)
                {
                    return Reply {
                        status: "403 Forbidden",
                        headers: format!(
                            "WWW-Authenticate: Bearer error=\"insufficient_scope\", scope=\"{needed}\"\r\n"
                        ),
                        body: String::new(),
                    };
                }
                drop(log);
                mcp(&mut server, &request)
            }
            _ => Reply::status("404 Not Found"),
        }
    });
    *address.lock().expect("unpoisoned") = Some(served);
    served
}

/// A parsed HTTP request. Header names and values are lowercased.
struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<String>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")).map(str::to_owned))
    }

    fn query(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(self.query.as_bytes())
            .into_owned()
            .collect()
    }
}

struct Reply {
    status: &'static str,
    headers: String,
    body: String,
}

impl Reply {
    fn status(status: &'static str) -> Self {
        Self {
            status,
            headers: String::new(),
            body: String::new(),
        }
    }

    fn json(body: Value) -> Self {
        Self {
            status: "200 OK",
            headers: "Content-Type: application/json\r\n".to_owned(),
            body: body.to_string(),
        }
    }
}

/// Serves `handle` on a local port until the process exits, one request per
/// connection.
fn serve(mut handle: impl FnMut(Request) -> Reply + Send + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port is free");
    let address = listener.local_addr().expect("the listener is bound");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = respond(&mut handle, stream);
        }
    });
    address
}

fn respond(handle: &mut impl FnMut(Request) -> Reply, stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut start = String::new();
    reader.read_line(&mut start)?;
    let mut words = start.split_whitespace();
    let method = words.next().unwrap_or("").to_owned();
    let target = words.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end().to_owned();
        if line.is_empty() {
            break;
        }
        headers.push(line.to_ascii_lowercase());
    }
    let mut request = Request {
        method,
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
        body: Vec::new(),
    };
    let length: usize = request
        .header("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    request.body = vec![0; length];
    reader.read_exact(&mut request.body)?;
    let reply = handle(request);
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
        reply.status,
        reply.body.len(),
        reply.headers,
        reply.body
    )
}

/// Answers an MCP request with a session. Tool calls answer as server-sent
/// events; everything else as JSON.
fn mcp(server: &mut MockServer, request: &Request) -> Reply {
    let message: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let method = message["method"].as_str().unwrap_or("").to_owned();
    if method != "initialize" && request.header("mcp-session-id").as_deref() != Some("mock-session")
    {
        return Reply {
            status: "400 Bad Request",
            headers: String::new(),
            body: "no session".to_owned(),
        };
    }
    let out = server.handle(&message);
    if message.get("id").is_none() {
        return Reply::status("202 Accepted");
    }
    if method == "tools/call" {
        return Reply {
            status: "200 OK",
            headers: "Content-Type: text/event-stream\r\n".to_owned(),
            body: out
                .iter()
                .map(|message| format!("event: message\ndata: {message}\n\n"))
                .collect(),
        };
    }
    let session = if method == "initialize" {
        "Mcp-Session-Id: mock-session\r\n"
    } else {
        ""
    };
    Reply {
        status: "200 OK",
        headers: format!("Content-Type: application/json\r\n{session}"),
        body: out.last().map(Value::to_string).unwrap_or_default(),
    }
}
