//! What providers that stream have in common.

use crate::provider::{Delta, Deltas, Part, ProviderError};

/// Whether `response` is a stream of events. Some servers reply whole,
/// whatever they're asked.
pub(crate) fn streams(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/event-stream"))
}

/// Gives `read` the data of each of `response`'s server-sent events, which are
/// each one line.
pub(crate) async fn events(
    mut response: reqwest::Response,
    mut read: impl FnMut(&str) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let mut line = |line: &[u8]| {
        let line = std::str::from_utf8(line)
            .map_err(|error| ProviderError::Decode(format!("stream: {error}")))?;
        match line.strip_prefix("data:").map(str::trim) {
            Some(data) if !data.is_empty() => read(data),
            _ => Ok(()),
        }
    };
    let mut unread = Vec::new();
    while let Some(bytes) = response.chunk().await? {
        unread.extend_from_slice(&bytes);
        while let Some(end) = unread.iter().position(|byte| *byte == b'\n') {
            let whole: Vec<u8> = unread.drain(..=end).collect();
            line(&whole)?;
        }
    }
    line(&unread)
}

/// The error of a stream that ended before the server said it was done. What
/// it holds can't be trusted.
pub(crate) fn cut_off() -> ProviderError {
    ProviderError::Decode("the reply was cut off before it ended".to_owned())
}

/// Tells of a message written in blocks, whose text is joined by blank lines.
pub(crate) struct Blocks<'a> {
    deltas: Deltas<'a>,
    /// The last block with text in each part.
    reasoning: Option<usize>,
    content: Option<usize>,
}

impl<'a> Blocks<'a> {
    pub(crate) fn new(deltas: Deltas<'a>) -> Self {
        Self {
            deltas,
            reasoning: None,
            content: None,
        }
    }

    /// Tells of `text`, more of block `index`.
    pub(crate) fn tell(&mut self, index: usize, part: Part, text: &str) {
        if text.is_empty() {
            return;
        }
        let last = match part {
            Part::Reasoning => &mut self.reasoning,
            Part::Content => &mut self.content,
        };
        let joint = match last.replace(index) {
            Some(last) if last != index => "\n\n",
            _ => "",
        };
        let text = format!("{joint}{text}");
        (self.deltas)(Delta { part, text });
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::message::Message;
    use crate::provider::{Provider, Request, Response, ToolChoice};

    /// A server's reply, in the pieces it arrives in.
    pub(crate) struct Reply<'a> {
        pub(crate) status: &'a str,
        pub(crate) headers: &'a str,
        pub(crate) pieces: Vec<&'a [u8]>,
    }

    impl<'a> Reply<'a> {
        pub(crate) fn events(pieces: Vec<&'a [u8]>) -> Self {
            Self {
                status: "200 OK",
                headers: "content-type: text/event-stream",
                pieces,
            }
        }
    }

    /// Streams a message from the provider `connect` makes for the URL of a
    /// server that gives `replies`, one a request. Returns it, what was told
    /// meanwhile, and the requests.
    pub(crate) async fn stream<P: Provider>(
        connect: impl FnOnce(String) -> P,
        replies: &[Reply<'_>],
    ) -> (Result<Response, ProviderError>, Vec<Delta>, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = connect(format!("http://{}", listener.local_addr().unwrap()));
        let requests = Mutex::new(Vec::new());
        let serve = async {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                socket.set_nodelay(true).unwrap();
                let mut request = Vec::new();
                while !is_whole(&request) {
                    assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
                }
                let request = String::from_utf8(request).unwrap();
                requests.lock().unwrap().push(request);
                let Reply {
                    status, headers, ..
                } = reply;
                let head = format!("HTTP/1.1 {status}\r\n{headers}\r\nconnection: close\r\n\r\n");
                socket.write_all(head.as_bytes()).await.unwrap();
                for piece in &reply.pieces {
                    socket.write_all(piece).await.unwrap();
                    tokio::task::yield_now().await;
                }
            }
            std::future::pending::<()>().await;
        };
        let told = Mutex::new(Vec::new());
        let deltas = |delta| told.lock().unwrap().push(delta);
        let messages = [Message::user("hi")];
        let request = Request {
            messages: &messages,
            tools: &[],
            tool_choice: ToolChoice::Auto,
            format: None,
        };
        let response = tokio::select! {
            response = provider.stream(request, &deltas) => response,
            () = serve => unreachable!("it serves until there's a response"),
        };
        let requests = requests.into_inner().unwrap();
        (response, told.into_inner().unwrap(), requests)
    }

    /// Whether `request` has all of its body.
    fn is_whole(request: &[u8]) -> bool {
        let request = String::from_utf8_lossy(request);
        let Some((head, body)) = request.split_once("\r\n\r\n") else {
            return false;
        };
        let head = head.to_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .expect("the request says how long it is");
        body.len() >= length.trim().parse().unwrap()
    }

    /// Joins what `deltas` told of `part`.
    pub(crate) fn joined(deltas: &[Delta], part: Part) -> String {
        let deltas = deltas.iter().filter(|delta| delta.part == part);
        deltas.map(|delta| delta.text.as_str()).collect()
    }
}
