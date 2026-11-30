//! A scripted MCP server, served over stdio by the `mock-mcp` binary or over
//! HTTP by [`serve_http`].

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use serde_json::{Value, json};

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
pub fn serve_http(mut server: MockServer, token: Option<String>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port is free");
    let address = listener.local_addr().expect("the listener is bound");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = respond(&mut server, token.as_deref(), stream);
        }
    });
    address
}

fn respond(server: &mut MockServer, token: Option<&str>, stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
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
    let header = |name: &str| {
        headers
            .iter()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")).map(str::to_owned))
    };
    let length: usize = header("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let message: Value = serde_json::from_slice(&body).unwrap_or_default();
    let method = message["method"].as_str().unwrap_or("").to_owned();

    let mut stream = stream;
    let send = |stream: &mut TcpStream, status: &str, extra: &str, body: &str| {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
            body.len()
        )
    };
    if let Some(token) = token
        && header("authorization") != Some(format!("bearer {}", token.to_ascii_lowercase()))
    {
        return send(&mut stream, "401 Unauthorized", "", "");
    }
    if method != "initialize" && header("mcp-session-id").as_deref() != Some("mock-session") {
        return send(&mut stream, "400 Bad Request", "", "no session");
    }
    let out = server.handle(&message);
    if message.get("id").is_none() {
        return send(&mut stream, "202 Accepted", "", "");
    }
    if method == "tools/call" {
        let events: String = out
            .iter()
            .map(|message| format!("event: message\ndata: {message}\n\n"))
            .collect();
        return send(
            &mut stream,
            "200 OK",
            "Content-Type: text/event-stream\r\n",
            &events,
        );
    }
    let session = if method == "initialize" {
        "Mcp-Session-Id: mock-session\r\n"
    } else {
        ""
    };
    let body = out.last().map(Value::to_string).unwrap_or_default();
    send(
        &mut stream,
        "200 OK",
        &format!("Content-Type: application/json\r\n{session}"),
        &body,
    )
}
