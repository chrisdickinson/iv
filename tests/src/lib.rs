//! Shared fixtures for the workspace's integration tests.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use ivcore::Schema;
use ivllm::{FinishReason, Message, Provider, ProviderError, Request, Response, ToolChoice, Usage};

pub mod mcp;

/// Returns an empty directory named for `name`, unique to this process.
#[track_caller]
pub fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("iv-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// What a [`ScriptedProvider`] received in one request.
#[derive(Clone, Debug)]
pub struct Seen {
    pub messages: Vec<Message>,
    pub tools: Vec<String>,
    pub tool_choice: ToolChoice,
    pub format: Option<Schema>,
}

/// A provider that answers with a fixed sequence of assistant messages and
/// records each request.
#[derive(Debug, Default)]
pub struct ScriptedProvider {
    replies: Mutex<VecDeque<Response>>,
    seen: Mutex<Vec<Seen>>,
}

impl ScriptedProvider {
    /// Returns a provider that answers with `replies`, finishing each with
    /// `ToolCalls` if it calls tools and `Stop` otherwise.
    pub fn new(replies: impl IntoIterator<Item = Message>) -> Self {
        Self::responses(replies.into_iter().map(|message| {
            let finish = if message.tool_calls().is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            };
            Response {
                message,
                finish,
                usage: Usage::default(),
            }
        }))
    }

    /// Returns a provider that answers with `responses` as given.
    pub fn responses(responses: impl IntoIterator<Item = Response>) -> Self {
        Self {
            replies: Mutex::new(responses.into_iter().collect()),
            seen: Mutex::default(),
        }
    }

    #[track_caller]
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("lock is never poisoned").clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    fn model(&self) -> &str {
        "script"
    }

    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError> {
        self.seen
            .lock()
            .expect("lock is never poisoned")
            .push(Seen {
                messages: request.messages.to_vec(),
                tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
                tool_choice: request.tool_choice,
                format: request.format.cloned(),
            });
        self.replies
            .lock()
            .expect("lock is never poisoned")
            .pop_front()
            .ok_or_else(|| ProviderError::Decode("the script is exhausted".to_owned()))
    }
}
