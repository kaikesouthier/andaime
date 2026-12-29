//! A small server for the pages in `tests/pages`, and one look at one of them.

use crate::common;
use andaime_web::browse::Action;
use andaime_web::browse::look::{Kind, Report, Seen, SignIn, Theme, View, Visit, look};
use andaime_web::cdp::Cdp;
use base64::Engine as _;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::Instant;
use url::Url;

/// Serves `tests/pages` with clean addresses, as the tool's own static server does.
async fn serve() -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
                if let Some(who) = path.strip_prefix("session?") {
                    let to = if who.starts_with("mail=ana") {
                        "Location: /account\r\nSet-Cookie: session=test-1; Path=/; HttpOnly"
                    } else {
                        "Location: /signin?wrong"
                    };
                    let reply = format!("HTTP/1.1 302 Found\r\n{to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = socket.write_all(reply.as_bytes()).await;
                    return;
                }
                let path = path.split('?').next().unwrap_or_default().to_owned();
                let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pages");
                let signed_in =
                    head.lines().any(|l| l.to_ascii_lowercase().starts_with("cookie:") && l.contains("session=test-1"));
                let path = if path == "account" && signed_in { "good".to_owned() } else { path };
                let file = [path.clone(), format!("{path}.html")].iter().map(|f| dir.join(f)).find(|f| f.is_file());
                let kind = match file.as_deref().and_then(Path::extension).and_then(|e| e.to_str()) {
                    Some("css") => "text/css",
                    Some("svg") => "image/svg+xml",
                    _ => "text/html; charset=utf-8",
                };
                if path == "account" && !signed_in {
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let (status, body) = file.map_or(("404 Not Found", b"<h1>Not here</h1>".to_vec()), |f| {
                    ("200 OK", std::fs::read(f).unwrap())
                });
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    Url::parse(&base).unwrap()
}

pub(super) fn view(path: &str, width: u32, theme: Theme) -> View {
    View { path: path.into(), width, theme }
}

pub(super) async fn see(views: Vec<View>, actions: Vec<Action>, full_page: bool) -> Report {
    see_as(&[], views, actions, full_page).await
}

/// [`see`] with these cookies.
pub(super) async fn see_as(
    cookies: &[(&str, &str)],
    views: Vec<View>,
    actions: Vec<Action>,
    full_page: bool,
) -> Report {
    show(cookies, None, views, actions, full_page).await
}

/// [`see`] after signing in at `page` with `actions`.
pub(super) async fn see_signed_in(page: &str, actions: Vec<Action>, views: Vec<View>) -> Report {
    show(&[], Some(SignIn { page: page.into(), actions }), views, Vec::new(), true).await
}

async fn show(
    cookies: &[(&str, &str)],
    sign_in: Option<SignIn>,
    views: Vec<View>,
    actions: Vec<Action>,
    full_page: bool,
) -> Report {
    let Some(browser) = common::browser() else { panic!("no browser found: set ANDAIME_TEST_BROWSER") };
    let (mut child, ws, _profile) = common::launch(&browser).await;
    let visit = Visit {
        origin: serve().await,
        views,
        cookies: cookies.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect(),
        sign_in,
        wait_for: None,
        actions,
        full_page,
        load_timeout: Duration::from_secs(20),
        deadline: Instant::now() + Duration::from_secs(90),
    };
    let started = Instant::now();
    let report = look(Cdp::new(ws), &visit).await.unwrap();
    println!("{} views in {:?}, {}", report.seen.len(), started.elapsed(), report.browser);
    for seen in &report.seen {
        println!("\n{}: {:?} \"{}\", {} px, {:?}", seen.view, seen.status, seen.title, seen.height, seen.failed);
        for p in &seen.problems {
            println!("  {:?} ×{}: {}", p.kind, p.count, p.text);
        }
        println!("  notes: {:?}", seen.notes);
        if let (Some(shot), Some(dir)) = (&seen.shot, std::env::var_os("ANDAIME_TEST_PICTURES")) {
            let jpeg = base64::engine::general_purpose::STANDARD.decode(&shot.jpeg).unwrap();
            println!("  picture: {} bytes, {} columns, cut: {}", jpeg.len(), shot.columns, shot.cut);
            let name = seen.view.to_string().replace(['/', ' ', ',', '?', '='], "_");
            std::fs::write(Path::new(&dir).join(format!("{name}.jpg")), jpeg).unwrap();
        }
    }
    println!("hosts: {:?}, links left: {}", report.hosts, report.links_left);
    let _ = child.wait().await;
    report
}

pub(super) fn kinds(seen: &Seen) -> Vec<Kind> {
    seen.problems.iter().map(|p| p.kind).collect()
}

/// What was said about `kind` in a view.
pub(super) fn said(seen: &Seen, kind: Kind) -> String {
    seen.problems.iter().filter(|p| p.kind == kind).map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n")
}
