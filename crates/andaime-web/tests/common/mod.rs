//! A real browser for the tests that need one, reached over a local WebSocket (in production it
//! speaks over a pipe; the same protocol client drives both).

use andaime_web::cdp::{CdpError, Transport};
use async_trait::async_trait;
use futures::{SinkExt as _, StreamExt as _};
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub(crate) struct Ws(WebSocketStream<MaybeTlsStream<TcpStream>>);

#[async_trait]
impl Transport for Ws {
    async fn send(&mut self, message: String) -> Result<(), CdpError> {
        self.0.send(Message::text(message)).await.map_err(|e| CdpError::Invalid(e.to_string()))
    }

    async fn recv(&mut self) -> Result<String, CdpError> {
        loop {
            match self.0.next().await {
                Some(Ok(Message::Text(t))) => return Ok(t.to_string()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(CdpError::Invalid(e.to_string())),
                None => return Err(CdpError::Closed),
            }
        }
    }
}

/// The browser in `ANDAIME_TEST_BROWSER`, else Chromium, Chrome or Edge where they are installed.
pub(crate) fn browser() -> Option<PathBuf> {
    if let Some(b) = std::env::var_os("ANDAIME_TEST_BROWSER") {
        return Some(PathBuf::from(b));
    }
    let candidates = [
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    ];
    candidates.iter().map(PathBuf::from).find(|p| p.exists())
}

/// Starts `browser` headless with a debugging port of its own choosing, and connects to it.
pub(crate) async fn launch(browser: &std::path::Path) -> (tokio::process::Child, Ws, tempfile::TempDir) {
    let profile = tempfile::tempdir().unwrap();
    let mut command = tokio::process::Command::new(browser);
    command
        .arg("--headless=new")
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-blink-features=AutomationControlled",
            "--enable-unsafe-swiftshader",
            "--disable-gpu",
        ])
        .arg("about:blank")
        .kill_on_drop(true);
    if cfg!(unix) {
        command.arg("--no-sandbox");
    }
    let child = command.spawn().unwrap();
    let port_file = profile.path().join("DevToolsActivePort");
    let mut found = None;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&port_file)
            && text.lines().count() >= 2
        {
            found = Some(text);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = found.expect("the browser wrote no DevToolsActivePort");
    let mut lines = text.lines();
    let (port, path) = (lines.next().unwrap().trim(), lines.next().unwrap().trim());
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}{path}")).await.unwrap();
    (child, Ws(ws), profile)
}
