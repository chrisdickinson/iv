//! A client of [`STATELESS_VERSION`], for programs that use a server's Tasks and
//! Events themselves. Each request stands alone, and says who it's from.

use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use futures::stream::{self, BoxStream, StreamExt};
use serde_json::{Value, json};

use super::RpcError;
use super::server::{EVENTS, Era, STATELESS_VERSION, TASKS, encode, named_by};

/// The parts of a response's body, as they come.
pub type Body = BoxStream<'static, anyhow::Result<Vec<u8>>>;

/// What a server answered a request with.
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Body,
}

/// Carries requests to a server.
#[async_trait]
pub trait Channel: Send + Sync {
    /// Posts `message`, returning once the answer begins. Dropping the answer's
    /// body hangs up.
    async fn post(&self, headers: HeaderMap, message: Value) -> anyhow::Result<Answer>;
}

/// Posts to a URL.
pub struct Http {
    pub client: reqwest::Client,
    pub url: url::Url,
}

#[async_trait]
impl Channel for Http {
    async fn post(&self, headers: HeaderMap, message: Value) -> anyhow::Result<Answer> {
        let request = self.client.post(self.url.clone()).headers(headers);
        let response = request.json(&message).send().await;
        let response = response.with_context(|| format!("connecting to {}", self.url))?;
        Ok(Answer {
            status: response.status(),
            headers: response.headers().clone(),
            body: stream::try_unfold(response, |mut response| async {
                let part = response.chunk().await.context("the connection dropped")?;
                Ok(part.map(|part| (part.to_vec(), response)))
            })
            .boxed(),
        })
    }
}

/// A server, as a client named `name`.
pub struct Stateless {
    channel: Box<dyn Channel>,
    name: String,
    next: AtomicU64,
}

impl Stateless {
    pub fn new(channel: impl Channel + 'static, name: &str) -> Self {
        Self {
            channel: Box::new(channel),
            name: name.to_owned(),
            next: AtomicU64::new(1),
        }
    }

    /// Makes a request, and returns its result. An error response is an
    /// [`RpcError`].
    pub async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let mut messages = self.open(method, params).await?;
        while let Some(message) = messages.next().await? {
            if let Message::Response(response) = message {
                return Ok(response?);
            }
        }
        anyhow::bail!("the server hung up without answering `{method}`")
    }

    /// Makes a request, and returns everything the server says to it.
    pub async fn open(&self, method: &str, mut params: Value) -> anyhow::Result<Messages> {
        params["_meta"][Era::VERSION] = json!(STATELESS_VERSION);
        params["_meta"][Era::CLIENT] =
            json!({"name": self.name, "version": env!("CARGO_PKG_VERSION")});
        params["_meta"][Era::CAPABILITIES] = json!({"extensions": {TASKS: {}, EVENTS: {}}});
        let mut headers = HeaderMap::new();
        let mut set = |name: &'static str, value: &str| -> anyhow::Result<()> {
            let value = HeaderValue::from_str(value)?;
            headers.insert(HeaderName::from_static(name), value);
            Ok(())
        };
        set("accept", "application/json, text/event-stream")?;
        set("mcp-protocol-version", STATELESS_VERSION)?;
        set("mcp-method", method)?;
        let name = named_by(method).and_then(|key| params[key].as_str());
        if let Some(name) = name {
            set("mcp-name", &encode(name))?;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let Answer {
            status,
            headers,
            body,
        } = self.channel.post(headers, message).await?;
        let kind = headers.get(header::CONTENT_TYPE);
        let kind = kind.and_then(|kind| kind.to_str().ok()).unwrap_or_default();
        let mut messages = Messages {
            body,
            events: Events::default(),
            whole: None,
        };
        if kind.starts_with("text/event-stream") {
            return Ok(messages);
        }
        let mut read = Vec::new();
        while let Some(part) = messages.body.next().await {
            read.extend(part?);
        }
        if !kind.starts_with("application/json") {
            let said: String = String::from_utf8_lossy(&read).chars().take(200).collect();
            anyhow::bail!("HTTP {status}: {said}");
        }
        messages.whole = Some(serde_json::from_slice(&read).context("parsing the response")?);
        Ok(messages)
    }
}

/// One message of a server's.
#[derive(Debug)]
pub enum Message {
    Notification {
        method: String,
        params: Value,
    },
    /// The answer, which is the last.
    Response(Result<Value, RpcError>),
}

impl From<Value> for Message {
    fn from(mut message: Value) -> Self {
        if let Some(method) = message["method"].as_str().map(str::to_owned) {
            let params = message["params"].take();
            return Self::Notification { method, params };
        }
        Self::Response(match message.get("error") {
            Some(error) => Err(error.into()),
            None => Ok(message["result"].take()),
        })
    }
}

/// What a server says to a request, until it's answered. Dropping it hangs up.
pub struct Messages {
    body: Body,
    events: Events,
    /// The answer, if that's all it said.
    whole: Option<Value>,
}

impl Messages {
    /// Returns the next message, or `None` if the server hung up.
    pub async fn next(&mut self) -> anyhow::Result<Option<Message>> {
        if let Some(whole) = self.whole.take() {
            return Ok(Some(whole.into()));
        }
        loop {
            if let Some(event) = self.events.next() {
                let message: Value = serde_json::from_slice(&event).context("parsing an event")?;
                return Ok(Some(message.into()));
            }
            match self.body.next().await {
                Some(part) => self.events.read.extend(part?),
                None => return Ok(None),
            }
        }
    }
}

/// Reads server-sent events as they come.
#[derive(Default)]
struct Events {
    read: Vec<u8>,
    /// How much of `read` has no line's end in it.
    searched: usize,
    /// The data of the event being read.
    data: Option<Vec<u8>>,
}

impl Events {
    /// Returns the data of the next event, if all of it is here.
    fn next(&mut self) -> Option<Vec<u8>> {
        let mut start = 0;
        let found = loop {
            let end = self.read[self.searched..]
                .iter()
                .position(|byte| *byte == b'\n');
            let Some(end) = end.map(|end| self.searched + end) else {
                self.searched = self.read.len();
                break None;
            };
            let line = &self.read[start..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            start = end + 1;
            self.searched = start;
            if line.is_empty() {
                if let Some(data) = self.data.take() {
                    break Some(data);
                }
            } else if let Some(value) = line.strip_prefix(b"data:") {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                match &mut self.data {
                    Some(data) => {
                        data.push(b'\n');
                        data.extend(value);
                    }
                    None => self.data = Some(value.to_vec()),
                }
            }
        };
        self.read.drain(..start);
        self.searched -= start;
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_events_are_read_however_theyre_split() {
        let body = b": comment\r\n\r\nevent: message\ndata: {\"a\":\ndata: 1}\n\ndata:{}\n\n";
        for size in [1, 7, body.len()] {
            let mut events = Events::default();
            let mut read = Vec::new();
            for part in body.chunks(size) {
                events.read.extend(part);
                while let Some(event) = events.next() {
                    read.push(String::from_utf8(event).unwrap());
                }
            }
            assert_eq!(read, ["{\"a\":\n1}", "{}"], "in parts of {size}");
        }
    }
}
