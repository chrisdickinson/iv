//! Against a live MCP server: `IV_MCP_LIVE_URL` names a streamable HTTP
//! endpoint, or `IV_MCP_LIVE_COMMAND` a command line to spawn. Ignored by
//! default; `IV_MCP_LIVE_TOOL` names a tool to call without arguments.

use ivagent::mcp::{Auth, McpServer, Transport};
use ivagent::{Remote, Scope};
use serde_json::json;

#[tokio::test]
#[ignore = "needs a live server"]
async fn test_live_server_lists_and_calls() {
    let transport = match std::env::var("IV_MCP_LIVE_URL") {
        Ok(url) => Transport::Http {
            url,
            auth: Auth::None,
        },
        Err(_) => {
            let line = std::env::var("IV_MCP_LIVE_COMMAND")
                .expect("IV_MCP_LIVE_URL or IV_MCP_LIVE_COMMAND is set");
            let mut words = line.split_whitespace().map(str::to_owned);
            Transport::Stdio {
                command: words.next().expect("a command"),
                args: words.collect(),
                env: Default::default(),
                dir: std::env::current_dir().unwrap(),
            }
        }
    };
    let server = McpServer::new(transport);
    let connection = server.connect(&Scope::Runner).await.unwrap();
    let tools = connection.tools().await.unwrap();
    for offer in &tools {
        println!(
            "{}: {:?}",
            offer.name,
            offer.parameters.as_ref().map(|s| s.brief().to_string())
        );
    }
    let tool = std::env::var("IV_MCP_LIVE_TOOL").unwrap_or_else(|_| "list-tags".to_owned());
    println!("{:?}", connection.call(&tool, json!({})).await);
}
