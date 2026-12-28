//! The browse driver against a real Chromium (or Edge), on a local page that renders with
//! JavaScript. Ignored by default: it needs a browser on the machine. Run it with
//!
//!   cargo test -p andaime-web --test real_browser -- --ignored
//!
//! It finds the browser in `ANDAIME_TEST_BROWSER`, else Chromium or Chrome on PATH (Linux), else
//! Edge where Windows installs it. In production the browser speaks over a pipe
//! (`--remote-debugging-pipe`, see `andaime-tools`); this test reaches it over a local WebSocket
//! instead, which the same protocol client drives.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use andaime_web::browse::{Action, Gate, Plan, drive};
use andaime_web::cdp::Cdp;
use async_trait::async_trait;
use common::{browser, launch};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use url::Url;

struct Recorder(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl Gate for Recorder {
    async fn admit(&mut self, url: &Url) -> Result<(), String> {
        self.0.lock().unwrap().push(url.to_string());
        if url.path() == "/forbidden" { Err("refused by the test gate".into()) } else { Ok(()) }
    }
}

const PAGE: &str = r#"<!doctype html><html><head><title>Loading</title></head><body>
<div id="app">Loading…</div>
<script>
setTimeout(() => {
  document.title = "Rendered page";
  document.getElementById("app").innerHTML =
    '<h1>Rendered by JavaScript</h1><p>Only a browser sees this.</p>' +
    '<p style="display:none">hidden words</p>' +
    '<input id="q"><input id="pw" type="password">' +
    '<button id="go" onclick="location.href=\'/next?q=\' + encodeURIComponent(document.getElementById(\'q\').value)">Go</button>' +
    '<a id="bad" href="/forbidden">forbidden</a>';
}, 300);
</script></body></html>"#;

const NEXT: &str = "<!doctype html><title>Next</title><h1>The next page</h1><p>It came from a click.</p>";

async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (status, body) = if path == "/" {
                    ("200 OK", PAGE)
                } else if path.starts_with("/next") {
                    ("200 OK", NEXT)
                } else {
                    ("404 Not Found", "no")
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

#[tokio::test]
#[ignore = "needs a Chromium or Edge on this machine"]
async fn a_javascript_page_is_loaded_acted_on_and_read() {
    let Some(browser) = browser() else { panic!("no browser found: set ANDAIME_TEST_BROWSER") };
    let base = serve().await;
    let (mut child, ws, _profile) = launch(&browser).await;

    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Recorder(Arc::clone(&seen));
    let plan = Plan {
        url: Url::parse(&format!("{base}/")).unwrap(),
        wait_for: Some("#app h1".into()),
        actions: vec![Action::Type { selector: "#pw".into(), text: "secret".into(), submit: false }],
        screenshot: true,
        load_timeout: Duration::from_secs(20),
        captcha: andaime_web::browse::CaptchaOptions::default(),
        proxy_auth: None,
        ax: false,
    };
    let out = drive(Cdp::new(ws), &plan, &mut gate).await.unwrap();
    assert_eq!(out.title, "Rendered page");
    assert_eq!(out.status, Some(200));
    assert!(out.html.contains("Rendered by JavaScript"), "{}", out.html);
    assert!(out.html.contains("data-andaime-hidden"), "hidden elements are marked");
    assert!(out.notes.iter().any(|n| n.contains("never fills in credentials")), "{:?}", out.notes);
    let shot = out.screenshot.unwrap();
    assert!(shot.starts_with(b"\x89PNG"), "a PNG");
    assert!(out.picture.is_some_and(|p| p.starts_with("/9j/")), "and a JPEG of it, in base64");
    assert!(out.browser.contains('/'), "the browser's own product name: {}", out.browser);

    // A new browser for the second plan: drive asks the browser to close at the end.
    let _ = child.wait().await;
    let (mut child, ws, _profile) = launch(&browser).await;
    let plan = Plan {
        url: Url::parse(&format!("{base}/")).unwrap(),
        wait_for: Some("#go".into()),
        actions: vec![
            Action::Type { selector: "#q".into(), text: "hello world".into(), submit: false },
            Action::Click("#go".into()),
            Action::WaitFor("h1".into()),
        ],
        screenshot: false,
        load_timeout: Duration::from_secs(20),
        captcha: andaime_web::browse::CaptchaOptions::default(),
        proxy_auth: None,
        ax: false,
    };
    let out = drive(Cdp::new(ws), &plan, &mut gate).await.unwrap();
    assert!(out.url.ends_with("/next?q=hello%20world"), "{}", out.url);
    assert!(out.html.contains("It came from a click."), "{}", out.html);
    assert_eq!(out.title, "Next");
    let seen = seen.lock().unwrap().clone();
    assert!(seen.iter().any(|u| u.ends_with("/next?q=hello%20world")), "every page went through the gate: {seen:?}");
    let _ = child.wait().await;
}
