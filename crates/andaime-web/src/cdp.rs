//! A small Chrome DevTools Protocol client: commands out, responses and events in.
//!
//! It speaks the protocol itself, nothing built on it: no WebDriver, no chromedriver. The
//! browser is started with `--remote-debugging-pipe`, which reads commands on its file
//! descriptor 3 and writes on 4, each message JSON ended by a NUL byte ([`Pipe`]). There is no
//! port, so nothing else in the container can reach the browser's debugger.

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

/// The largest message read: a screenshot or a page's HTML comes as one message.
pub const MAX_MESSAGE: usize = 48 * 1024 * 1024;

/// Why talking to the browser failed.
#[derive(Debug, thiserror::Error)]
pub enum CdpError {
    #[error("the browser closed the connection")]
    Closed,
    #[error("talking to the browser failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("the browser sent a message over {} MiB", MAX_MESSAGE / (1024 * 1024))]
    TooLarge,
    #[error("the browser sent a message that is not valid: {0}")]
    Invalid(String),
}

/// Where protocol messages travel: one whole JSON message per call.
#[async_trait]
pub trait Transport: Send {
    /// Sends one message.
    ///
    /// # Errors
    /// The connection is gone.
    async fn send(&mut self, message: String) -> Result<(), CdpError>;
    /// The next message.
    ///
    /// # Errors
    /// The connection is gone, or the message is too large.
    async fn recv(&mut self) -> Result<String, CdpError>;
}

/// The browser's `--remote-debugging-pipe`: messages ended by a NUL byte.
pub struct Pipe<R, W> {
    reader: BufReader<R>,
    writer: W,
    /// Bytes read from the pipe that do not yet hold a whole NUL-ended message. Kept here so a
    /// caller that cancels `recv` (a timeout in the driver) does not lose them.
    partial: Vec<u8>,
}

impl<R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send> Pipe<R, W> {
    /// Reads the browser's messages from `reader` (its descriptor 4), writes commands to
    /// `writer` (its descriptor 3).
    pub fn new(reader: R, writer: W) -> Self {
        Self { reader: BufReader::with_capacity(64 * 1024, reader), writer, partial: Vec::new() }
    }
}

#[async_trait]
impl<R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send> Transport for Pipe<R, W> {
    async fn send(&mut self, message: String) -> Result<(), CdpError> {
        let mut bytes = message.into_bytes();
        bytes.push(0);
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<String, CdpError> {
        loop {
            if let Some(end) = self.partial.iter().position(|&b| b == 0) {
                let mut rest = self.partial.split_off(end + 1);
                let mut message = std::mem::replace(&mut self.partial, std::mem::take(&mut rest));
                message.pop();
                return String::from_utf8(message).map_err(|e| CdpError::Invalid(e.to_string()));
            }
            // Bytes are appended to `partial` before the await ends and never dropped if this
            // future is cancelled, so the next `recv` continues the message.
            let buf = self.reader.fill_buf().await?;
            if buf.is_empty() {
                return Err(CdpError::Closed);
            }
            if self.partial.len().saturating_add(buf.len()) > MAX_MESSAGE {
                return Err(CdpError::TooLarge);
            }
            self.partial.extend_from_slice(buf);
            let used = buf.len();
            self.reader.consume(used);
        }
    }
}

/// What the browser sent.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    /// The answer to the command with this id: its result, or the browser's error message.
    Response { id: u64, result: Result<Value, String> },
    /// An event, from the target session it names (none: the browser itself).
    Event { method: String, params: Value, session: Option<String> },
}

/// A connection to the browser.
pub struct Cdp<T> {
    transport: T,
    next_id: u64,
}

impl<T: Transport> Cdp<T> {
    pub fn new(transport: T) -> Self {
        Self { transport, next_id: 1 }
    }

    /// Sends `method` with `params`, to the target `session` or (none) the browser. Returns the
    /// command's id; its answer comes through [`Cdp::recv`].
    ///
    /// # Errors
    /// The connection is gone.
    pub async fn send(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<u64, CdpError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"id": id, "method": method, "params": params});
        if let (Some(session), Some(obj)) = (session, message.as_object_mut()) {
            obj.insert("sessionId".to_owned(), Value::String(session.to_owned()));
        }
        self.transport.send(message.to_string()).await?;
        Ok(id)
    }

    /// The next message from the browser.
    ///
    /// # Errors
    /// The connection is gone, or the browser sent something that is not a protocol message.
    pub async fn recv(&mut self) -> Result<Incoming, CdpError> {
        let text = self.transport.recv().await?;
        parse(&text)
    }
}

/// One protocol message.
///
/// # Errors
/// It is not JSON, or neither a response nor an event.
pub fn parse(text: &str) -> Result<Incoming, CdpError> {
    let value: Value = serde_json::from_str(text).map_err(|e| CdpError::Invalid(e.to_string()))?;
    let session = value.get("sessionId").and_then(Value::as_str).map(str::to_owned);
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        let result = match value.get("error") {
            Some(err) => Err(err.get("message").and_then(Value::as_str).unwrap_or("unknown error").to_owned()),
            None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
        };
        return Ok(Incoming::Response { id, result });
    }
    match value.get("method").and_then(Value::as_str) {
        Some(method) => Ok(Incoming::Event {
            method: method.to_owned(),
            params: value.get("params").cloned().unwrap_or(Value::Null),
            session,
        }),
        None => Err(CdpError::Invalid("a message with neither an id nor a method".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_are_framed_by_nul_bytes_both_ways() {
        let (ours, theirs) = tokio::io::duplex(64);
        let (our_read, our_write) = tokio::io::split(ours);
        let (mut their_read, mut their_write) = tokio::io::split(theirs);
        let mut cdp = Cdp::new(Pipe::new(our_read, our_write));
        let browser = tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            let mut got = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                their_read.read_exact(&mut byte).await.unwrap();
                if byte[0] == 0 {
                    break;
                }
                got.push(byte[0]);
            }
            let command: Value = serde_json::from_slice(&got).unwrap();
            assert_eq!(command["method"], "Page.navigate");
            assert_eq!(command["sessionId"], "S1");
            let id = command["id"].as_u64().unwrap();
            // An event, then the answer, written in pieces smaller than the reader's buffer.
            let big = "x".repeat(200);
            let reply = format!(
                "{{\"method\":\"Page.lifecycleEvent\",\"params\":{{\"name\":\"{big}\"}},\"sessionId\":\"S1\"}}\0{{\"id\":{id},\"result\":{{\"frameId\":\"F\"}}}}\0"
            );
            for chunk in reply.as_bytes().chunks(7) {
                their_write.write_all(chunk).await.unwrap();
            }
        });
        let id = cdp.send(Some("S1"), "Page.navigate", json!({"url": "https://example.org/"})).await.unwrap();
        match cdp.recv().await.unwrap() {
            Incoming::Event { method, params, session } => {
                assert_eq!(method, "Page.lifecycleEvent");
                assert_eq!(params["name"].as_str().unwrap().len(), 200);
                assert_eq!(session.as_deref(), Some("S1"));
            }
            other @ Incoming::Response { .. } => panic!("{other:?}"),
        }
        assert_eq!(cdp.recv().await.unwrap(), Incoming::Response { id, result: Ok(json!({"frameId": "F"})) });
        browser.await.unwrap();
        assert!(matches!(cdp.recv().await, Err(CdpError::Closed)));
    }

    #[test]
    fn errors_and_bad_messages() {
        assert_eq!(
            parse(r#"{"id":3,"error":{"code":-32000,"message":"No node"}}"#).unwrap(),
            Incoming::Response { id: 3, result: Err("No node".to_owned()) }
        );
        assert!(matches!(parse("{}"), Err(CdpError::Invalid(_))));
        assert!(matches!(parse("nope"), Err(CdpError::Invalid(_))));
    }
}
