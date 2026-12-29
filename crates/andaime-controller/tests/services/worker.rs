//! A worker's session, scripted over the real channel, with its relay.

use crate::world::{CENSUS_KEY, PATIENCE, PVE_SECRET, World, holds};
use andaime_controller::sandbox::DEFAULT_IMAGE;
use andaime_core::ToolOutput;
use andaime_pki::WorkerIdentity;
use andaime_proto::{Capabilities, ControllerMsg, PROTOCOL_VERSION, SandboxCaps, ServiceAccess, WorkerMsg};
use andaime_worker::services::Relay;
use rustls::pki_types::ServerName;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

/// A scripted worker: its session, what it was sent, and its relay.
pub(super) struct Worker {
    say: mpsc::UnboundedSender<WorkerMsg>,
    /// Every message as it came over the wire.
    heard: mpsc::UnboundedReceiver<String>,
    pub(super) relay: Arc<Relay>,
    base: String,
}

impl Worker {
    /// Connects as `who`, with a relay unless it is `old`.
    pub(super) async fn open(w: &World, who: &WorkerIdentity, old: bool) -> Self {
        let port = w.ctl.worker_addr.port();
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let name = ServerName::try_from(andaime_pki::CONTROLLER_NAME).unwrap();
        let tls = who.client_config().unwrap();
        let mut stream = tokio_rustls::TlsConnector::from(Arc::clone(&tls)).connect(name, tcp).await.unwrap();
        let ask = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            andaime_proto::CONTROL_PATH
        );
        stream.write_all(ask.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
        let sandbox = SandboxCaps { ready: true, image: DEFAULT_IMAGE.into(), gate: true, ..SandboxCaps::default() };
        let capabilities =
            Capabilities { tools: vec!["shell".into()], slots: 4, services: true, sandbox, ..Capabilities::default() };
        let hello = WorkerMsg::Hello {
            protocol: PROTOCOL_VERSION,
            version: "test".into(),
            name: "scripted".into(),
            capabilities,
            running: vec![],
        };
        let mut hello: Value = serde_json::from_str(&hello.to_json().unwrap()).unwrap();
        if old {
            // A worker from before this says nothing of it.
            hello["capabilities"].as_object_mut().unwrap().remove("services").unwrap();
        }
        let (mut read, mut write) = tokio::io::split(stream);
        write.write_all(&frame(&hello.to_string())).await.unwrap();
        let (say, mut said) = mpsc::unbounded_channel::<WorkerMsg>();
        tokio::spawn(async move {
            while let Some(msg) = said.recv().await {
                if write.write_all(&frame(&msg.to_json().unwrap())).await.is_err() {
                    return;
                }
            }
        });
        let (tell, heard) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(text) = next_text(&mut read).await {
                if tell.send(text).is_err() {
                    return;
                }
            }
        });
        // It has no mirror to keep anything for: nobody asks for a package.
        let relay = Relay::new(&format!("127.0.0.1:{port}"), 0, std::path::Path::new("unused"));
        relay.welcomed(tls);
        let base = relay.on_loopback().await.unwrap();
        Self { say, heard, relay, base }
    }

    /// The call `id` as it came over the wire, and what it gets of the services. One made while the
    /// worker connects may come twice.
    pub(super) async fn call(&mut self, id: &str) -> (String, Option<Box<ServiceAccess>>) {
        loop {
            let text = tokio::time::timeout(PATIENCE, self.heard.recv()).await.unwrap().unwrap();
            if let ControllerMsg::Exec { exec_id, services, .. } = ControllerMsg::from_json(&text).unwrap()
                && exec_id == id
            {
                return (text, services);
            }
        }
    }

    /// The variables the command of the call `id` has, and the secret in them.
    pub(super) async fn variables(&mut self, id: &str) -> (HashMap<String, String>, String) {
        let (text, access) = self.call(id).await;
        assert!(!holds(text.as_bytes(), CENSUS_KEY) && !holds(text.as_bytes(), PVE_SECRET), "{text}");
        let access = access.unwrap();
        let vars = access.vars.iter().map(|v| (v.env.clone(), access.address(&self.base, &v.service))).collect();
        (vars, access.secret().to_owned())
    }

    pub(super) fn done(&self, exec_id: &str) {
        let output = ToolOutput::ok("done");
        self.say.send(WorkerMsg::ExecDone { exec_id: exec_id.to_owned(), output, duration_ms: 1 }).unwrap();
    }
}

/// An answer as the command gets it, head and all.
#[derive(Debug)]
pub(super) struct Got {
    pub(super) status: u16,
    pub(super) head: String,
    pub(super) body: Vec<u8>,
}

impl Got {
    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    /// The word of a refusal, which says in plain words what is wrong.
    pub(super) fn refusal(&self) -> (u16, String) {
        let body = self.json();
        assert_eq!(body["from"], "andaime", "{body}");
        assert!(body["error"].as_str().unwrap().len() > 10, "{body}");
        (self.status, body["code"].as_str().unwrap().to_owned())
    }
}

/// Asks as a program that tidies up no address would: the bytes go out as they are.
pub(super) async fn raw(address: &str, method: &str, rest: &str, headers: &str, body: &[u8]) -> Got {
    let (at, path) = address.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let mut stream = TcpStream::connect(at).await.unwrap();
    let head = format!("{method} /{path}{rest} HTTP/1.1\r\nHost: {at}\r\nConnection: close\r\n{headers}\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    // One that is turned away early may close before it has read everything.
    let _ = stream.write_all(body).await;
    let mut all = Vec::new();
    let _ = stream.read_to_end(&mut all).await;
    for secret in [CENSUS_KEY, PVE_SECRET] {
        assert!(!holds(&all, secret), "a key came back: {}", String::from_utf8_lossy(&all));
    }
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").expect("a whole head");
    let head = String::from_utf8_lossy(&all[..end]).to_ascii_lowercase();
    let mut body = all[end + 4..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = unchunked(&body);
    }
    Got { status: head.split(' ').nth(1).unwrap().parse().unwrap(), head, body }
}

fn unchunked(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line = rest.windows(2).position(|w| w == b"\r\n").expect("a chunk's length");
        let n = usize::from_str_radix(std::str::from_utf8(&rest[..line]).unwrap(), 16).unwrap();
        if n == 0 {
            return out;
        }
        out.extend(&rest[line + 2..line + 2 + n]);
        rest = &rest[line + 2 + n + 2..];
    }
}

/// `text` as one masked WebSocket frame, as a client sends it.
fn frame(text: &str) -> Vec<u8> {
    let mask = [7u8, 1, 9, 3];
    let mut out = vec![0x81, 0x80 | 127];
    out.extend(u64::try_from(text.len()).unwrap().to_be_bytes());
    out.extend(mask);
    out.extend(text.bytes().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    out
}

/// The next text frame; `None` once the controller has closed the connection.
async fn next_text(s: &mut (impl AsyncReadExt + Unpin)) -> Option<String> {
    loop {
        let op = s.read_u8().await.ok()? & 0x0f;
        let len = match s.read_u8().await.ok()? & 0x7f {
            126 => u64::from(s.read_u16().await.ok()?),
            127 => s.read_u64().await.ok()?,
            n => u64::from(n),
        };
        let mut payload = vec![0u8; usize::try_from(len).unwrap()];
        s.read_exact(&mut payload).await.ok()?;
        match op {
            1 => return Some(String::from_utf8(payload).unwrap()),
            8 => return None,
            _ => {}
        }
    }
}
