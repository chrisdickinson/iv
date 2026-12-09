//! A scripted MCP server over stdio, for tests. `MOCK_MCP_TOOLS` and
//! `MOCK_MCP_DRIFT` hold its tool listings as JSON arrays; see
//! [`MockServer`]. With `MOCK_MCP_LOG` set, notifications received are
//! appended to that file, one per line.

use std::io::{BufRead, Write};

use iv_tests::mcp::MockServer;
use serde_json::Value;

fn main() {
    let listings = |var: &str| -> Vec<Value> {
        std::env::var(var)
            .ok()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    };
    let mut server = MockServer {
        tools: listings("MOCK_MCP_TOOLS"),
        drift: listings("MOCK_MCP_DRIFT"),
    };
    let mut stdout = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if message.get("id").is_none()
            && let Ok(path) = std::env::var("MOCK_MCP_LOG")
            && let Ok(mut log) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(log, "{message}");
        }
        for reply in server.handle(&message) {
            if writeln!(stdout, "{reply}")
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return;
            }
        }
    }
}
