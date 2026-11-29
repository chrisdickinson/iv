//! Shared fixtures for the workspace's integration tests.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use ivllm::{FinishReason, Message, Provider, ProviderError, Request, Response, ToolChoice, Usage};

/// What a [`ScriptedProvider`] received in one request.
#[derive(Clone, Debug)]
pub struct Seen {
    pub messages: Vec<Message>,
    pub tools: Vec<String>,
    pub tool_choice: ToolChoice,
}

/// A provider that answers with a fixed sequence of assistant messages and
/// records each request.
#[derive(Debug, Default)]
pub struct ScriptedProvider {
    replies: Mutex<VecDeque<Message>>,
    seen: Mutex<Vec<Seen>>,
}

impl ScriptedProvider {
    pub fn new(replies: impl IntoIterator<Item = Message>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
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
            });
        let message = self
            .replies
            .lock()
            .expect("lock is never poisoned")
            .pop_front()
            .ok_or_else(|| ProviderError::Decode("the script is exhausted".to_owned()))?;
        let finish = if message.tool_calls().is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        Ok(Response {
            message,
            finish,
            usage: Usage::default(),
        })
    }
}
