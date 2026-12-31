//! The web tools against a local HTTP server, with the real curl. (These need curl on the
//! machine running the tests, as every worker and sandbox image has.)

use super::*;
use crate::testutil::ctx_in;
use crate::{Registry, ToolCtx};
use andaime_core::ToolOutput;
use serde_json::json;
use std::sync::Mutex;
use std::time::Instant as StdInstant;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

/// One request the server saw.
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    agent: String,
    cookie: bool,
    at: StdInstant,
}

type Route = fn(&str) -> Vec<u8>;

/// A tiny HTTP/1.1 server: one response per connection, chosen by `route` from the path.
struct Server {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    async fn start(route: Route) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let header = |name: &str| {
                        head.lines()
                            .find(|l| l.to_ascii_lowercase().starts_with(&format!("{name}:")))
                            .and_then(|l| l.get(name.len() + 1..))
                            .map(|v| v.trim().to_owned())
                    };
                    log.lock().unwrap().push(Seen {
                        path: path.clone(),
                        agent: header("user-agent").unwrap_or_default(),
                        cookie: header("cookie").is_some(),
                        at: StdInstant::now(),
                    });
                    if path == "/hang" {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                    let _ = socket.write_all(&route(&path)).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self { base, seen }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn count(&self, path: &str) -> usize {
        self.seen.lock().unwrap().iter().filter(|s| s.path == path).count()
    }
}

fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    let mut out = out.into_bytes();
    out.extend_from_slice(body);
    out
}

fn html(body: &str) -> Vec<u8> {
    response("200 OK", &[("Content-Type", "text/html; charset=utf-8")], body.as_bytes())
}

fn site(path: &str) -> Vec<u8> {
    match path {
        "/robots.txt" => response(
            "200 OK",
            &[("Content-Type", "text/plain")],
            b"User-agent: *\nDisallow: /private\n\nUser-agent: andaime\nDisallow: /not-for-andaime\nAllow: /\n",
        ),
        "/" | "/page" => html(
            "<html><head><title>Hosting notes</title></head><body>\
             <h1>Backups</h1><p>Proxmox Backup Server keeps <a href='/docs/pbs'>snapshots</a>.</p>\
             <ul><li>one</li><li>two</li></ul><script>var hidden = 1;</script></body></html>",
        ),
        "/private" | "/not-for-andaime/x" => html("<html><body><p>Not disallowed for the tool.</p></body></html>"),
        "/json" => response("200 OK", &[("Content-Type", "application/json")], br#"{"a":[1,2]}"#),
        "/r1" => response("302 Found", &[("Location", "/r2")], b""),
        "/r2" => response("301 Moved Permanently", &[("Location", "/page")], b""),
        "/loop" => response("302 Found", &[("Location", "/loop")], b""),
        "/cf" => response(
            "403 Forbidden",
            &[("Content-Type", "text/html"), ("cf-mitigated", "challenge")],
            include_bytes!("../../../andaime-web/tests/fixtures/cloudflare-challenge.html"),
        ),
        "/forbidden" => response(
            "403 Forbidden",
            &[("Content-Type", "text/html")],
            include_bytes!("../../../andaime-web/tests/fixtures/plain-403.html"),
        ),
        "/limited" => response(
            "429 Too Many Requests",
            &[("Content-Type", "text/html"), ("Retry-After", "60")],
            include_bytes!("../../../andaime-web/tests/fixtures/rate-limited-429.html"),
        ),
        "/missing" => response("404 Not Found", &[("Content-Type", "text/html")], b"<h1>Not here</h1>"),
        "/egress" => response(
            "403 Forbidden",
            &[("Content-Type", "text/plain"), ("X-Andaime-Egress", "blocked")],
            b"Andaime's egress proxy blocked it.",
        ),
        "/huge" => response("200 OK", &[("Content-Type", "text/plain")], &vec![b'x'; 6 * 1024 * 1024]),
        "/long" => {
            let mut text = String::new();
            for i in 0..12_000 {
                text.push_str(&format!("line {i} of a long page\n"));
            }
            response("200 OK", &[("Content-Type", "text/plain")], text.as_bytes())
        }
        _ => response("404 Not Found", &[("Content-Type", "text/plain")], b"no"),
    }
}

fn registry(timeout: Duration) -> Registry {
    Registry::with_web(WebSettings { allow_private: true, request_timeout: timeout, ..WebSettings::default() })
}

/// A resolver with a fixed table of answers; tests never touch real DNS.
#[derive(Debug)]
struct Fixed(std::collections::HashMap<String, Vec<std::net::IpAddr>>);

#[async_trait::async_trait]
impl urls::Resolve for Fixed {
    async fn resolve(&self, host: &str) -> std::io::Result<Vec<std::net::IpAddr>> {
        match self.0.get(host) {
            Some(addrs) => Ok(addrs.clone()),
            None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no such name in the test table")),
        }
    }
}

fn fixed(pairs: &[(&str, &[&str])]) -> Arc<dyn urls::Resolve> {
    let mut table = std::collections::HashMap::new();
    for (host, addrs) in pairs {
        let addrs: Vec<std::net::IpAddr> = addrs.iter().map(|a| a.parse().unwrap()).collect();
        table.insert((*host).to_owned(), addrs);
    }
    Arc::new(Fixed(table))
}

#[tokio::test]
async fn names_that_resolve_to_private_or_own_addresses_are_refused_without_real_dns() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let resolver = fixed(&[
        ("public.test", &["93.184.216.34"]),
        ("foo.nip.io", &["127.0.0.1"]),
        ("meta.test", &["169.254.169.254"]),
        ("six.test", &["2002:a00:1::"]),
        ("rebind.test", &["93.184.216.34", "10.0.0.1"]),
        ("worker.test", &["8.8.4.4"]),
        ("v6public.test", &["2606:4700:4700::1111"]),
    ]);
    let settings = WebSettings {
        resolver,
        own_addresses: Arc::new(["8.8.4.4".parse().unwrap()].into()),
        ..WebSettings::default()
    };
    let web = Web::new(settings.clone());
    let url = |raw: &str| Url::parse(raw).unwrap();
    // Public names pass admission (every guess is public and not the worker's own).
    assert!(web.admit(&url("http://public.test/")).await.is_ok());
    assert!(web.admit(&url("http://v6public.test/")).await.is_ok());
    // Literal public addresses still pass.
    assert!(web.admit(&url("http://93.184.216.34/")).await.is_ok());
    // Names resolving to loopback, metadata, 6to4 or a mixed public/private answer are refused.
    for (raw, needle) in [
        ("http://foo.nip.io/", "resolves to 127.0.0.1"),
        ("http://meta.test/", "resolves to 169.254.169.254"),
        ("http://six.test/", "resolves to 2002:a00:1::"),
        ("http://rebind.test/", "resolves to 10.0.0.1"),
        ("http://worker.test/", "address of this worker"),
        ("http://unknown.test/", "could not be resolved"),
        ("http://8.8.4.4/", "address of this worker"),
    ] {
        let err = web.admit(&url(raw)).await.unwrap_err().message();
        assert!(err.contains(needle), "{raw}: {err}");
    }
    // What a page the browser shows requests (a sub-frame's document, a script, an XHR/fetch)
    // gets the same URL and address rules, without the main frame's pace at the host.
    for (raw, needle) in [
        ("http://foo.nip.io/", "resolves to 127.0.0.1"),
        ("http://worker.test/", "address of this worker"),
        ("http://127.0.0.1/", "local or private address"),
        ("http://169.254.169.254/latest/meta-data/", "local or private address"),
        ("file:///etc/passwd", "only http and https"),
        ("http://user:pw@example.org/", "user name or password"),
    ] {
        let err = web.admit_resource(&url(raw)).await.unwrap_err().message();
        assert!(err.contains(needle), "{raw}: {err}");
    }
    assert!(web.admit_resource(&url("http://public.test/")).await.is_ok());
    let began = StdInstant::now();
    assert!(web.admit_resource(&url("http://public.test/a")).await.is_ok());
    assert!(web.admit_resource(&url("http://public.test/b")).await.is_ok());
    assert!(began.elapsed() < Duration::from_millis(500), "resources take no turn at the host");
    // The tool path reports the same refusal before asking curl.
    let reg = Registry::with_web(settings.clone());
    let out = fetch(&reg, &ctx, "http://foo.nip.io/").await;
    assert!(out.is_error && out.content.contains("resolves to 127.0.0.1"), "{}", out.content);
    let out = fetch(&reg, &ctx, "http://worker.test/").await;
    assert!(out.is_error && out.content.contains("address of this worker"), "{}", out.content);
    // Tests may allow private names: the resolver is skipped and local servers work (see below).
    let open = WebSettings { allow_private: true, ..settings };
    assert!(Web::new(open).admit(&url("http://foo.nip.io/")).await.is_ok());
}

async fn fetch(registry: &Registry, ctx: &ToolCtx, url: &str) -> ToolOutput {
    registry.run("web_fetch", json!({"url": url}), ctx).await
}

#[tokio::test]
async fn a_page_is_read_as_text_with_its_links_and_robots_is_not_asked() {
    let server = Server::start(site).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = registry(Duration::from_secs(10));
    let out = fetch(&reg, &ctx, &server.url("/page")).await;
    assert!(!out.is_error, "{}", out.content);
    let text = &out.content;
    assert!(text.starts_with(&format!("URL: {}\nTitle: Hosting notes\n", server.url("/page"))), "{text}");
    assert!(text.contains("# Backups") && text.contains("snapshots [1]") && text.contains("- one\n- two"), "{text}");
    assert!(text.contains(&format!("[1] {}", server.url("/docs/pbs"))), "{text}");
    assert!(!text.contains("hidden") && !text.contains("<p>"), "no script, no raw HTML: {text}");
    assert_eq!(out.metadata["status"], 200);
    let json = fetch(&reg, &ctx, &server.url("/json")).await;
    assert!(json.content.contains("{\n  \"a\": [\n    1,\n    2\n  ]\n}"), "{}", json.content);
    assert_eq!(server.count("/robots.txt"), 0, "robots.txt is never asked for");
    let seen = server.seen.lock().unwrap().clone();
    assert!(seen.iter().all(|s| s.agent.starts_with("andaime-fetch/")), "{seen:?}");
    assert!(seen.iter().all(|s| !s.cookie));
}

#[tokio::test]
async fn pages_and_redirects_are_fetched_without_reading_robots_txt() {
    let server = Server::start(site).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = registry(Duration::from_secs(10));
    for path in ["/not-for-andaime/x", "/private"] {
        let out = fetch(&reg, &ctx, &server.url(path)).await;
        assert!(!out.is_error, "{path}: {}", out.content);
    }
    assert_eq!(server.count("/robots.txt"), 0, "robots.txt is not consulted");
}

#[tokio::test]
async fn redirects_are_followed_and_capped() {
    let server = Server::start(site).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = registry(Duration::from_secs(10));
    let out = fetch(&reg, &ctx, &server.url("/r1")).await;
    assert!(!out.is_error, "{}", out.content);
    let want = format!("URL: {}\nRedirected from: {}\n", server.url("/page"), server.url("/r1"));
    assert!(out.content.starts_with(&want), "{}", out.content);
    assert_eq!(out.metadata["redirects"].as_array().unwrap().len(), 2);
    let out = fetch(&reg, &ctx, &server.url("/loop")).await;
    assert!(out.is_error && out.content.contains("redirected more than 5 times"), "{}", out.content);
}

#[tokio::test]
async fn blocks_are_final_and_never_retried() {
    let server = Server::start(site).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = registry(Duration::from_secs(10));
    for (path, kind) in [("/cf", "challenge"), ("/forbidden", "refused"), ("/limited", "rate_limited")] {
        let out = fetch(&reg, &ctx, &server.url(path)).await;
        assert!(out.is_error, "{path}");
        assert!(
            out.content.starts_with("This site blocks automated access: use another source."),
            "{path}: {}",
            out.content
        );
        assert_eq!(out.metadata["blocked"], kind, "{path}");
        assert!(!out.content.contains("Just a moment"), "the challenge page is not passed on");
        assert_eq!(server.count(path), 1, "{path} was asked once");
    }
    let out = fetch(&reg, &ctx, &server.url("/missing")).await;
    assert!(out.is_error && out.content.contains("answered HTTP 404"), "{}", out.content);
    assert!(out.content.contains("Not here"), "{}", out.content);
    let out = fetch(&reg, &ctx, &server.url("/egress")).await;
    assert!(out.is_error && out.content.contains("network profile"), "{}", out.content);
    assert_eq!(out.metadata["stopped"], "egress");
}

#[tokio::test]
async fn each_host_is_asked_at_most_once_a_second() {
    let server = Server::start(site).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = registry(Duration::from_secs(10));
    let (page, json) = (server.url("/page"), server.url("/json"));
    let (a, b, c) = tokio::join!(fetch(&reg, &ctx, &page), fetch(&reg, &ctx, &json), fetch(&reg, &ctx, &page));
    assert!(!a.is_error && !b.is_error && !c.is_error);
    let seen = server.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "three pages: {seen:?}");
    let mut at: Vec<StdInstant> = seen.iter().map(|s| s.at).collect();
    at.sort();
    for pair in at.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(gap >= Duration::from_millis(950), "requests {gap:?} apart");
    }
}

#[tokio::test]
async fn size_time_and_text_caps_hold() {
    let server = Server::start(site).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = registry(Duration::from_secs(2));
    let out = fetch(&reg, &ctx, &server.url("/huge")).await;
    assert!(out.is_error && out.content.contains("larger than 5 MB"), "{}", out.content);
    let started = StdInstant::now();
    let out = fetch(&reg, &ctx, &server.url("/hang")).await;
    assert!(out.is_error && out.content.contains("did not answer within 2 s"), "{}", out.content);
    assert!(started.elapsed() < Duration::from_secs(10));
    let out = fetch(&reg, &ctx, &server.url("/long")).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.truncated && out.content.len() <= 12_000, "{}", out.content.len());
    assert!(out.content.contains("line 0 of a long page"));
}

/// A page used to come whole, up to 100 KB: more than its reader could remember.
#[tokio::test]
async fn a_long_page_is_read_part_by_part_or_where_words_stand() {
    let server = Server::start(site).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = registry(Duration::from_secs(5));
    let read = async |mut input: serde_json::Value| {
        input["url"] = json!(server.url("/long"));
        reg.run("web_fetch", input, &ctx).await
    };
    let first = read(json!({})).await;
    let note = first.content.lines().last().unwrap();
    let next: usize = note.split("`offset`: ").nth(1).unwrap().split(';').next().unwrap().parse().unwrap();
    assert!(note.contains("of the page's 300890") && note.contains("`find`"), "{note}");
    assert!(first.content.contains("save it from the shell") && first.content.len() <= 12_000, "{}", first.content);
    let last_line = first.content.lines().rev().find(|l| l.starts_with("line ")).unwrap();
    let n: usize = last_line.split(' ').nth(1).unwrap().parse().unwrap();

    let second = read(json!({"offset": next, "limit": 25_000})).await;
    let start = format!("\n\nline {} of a long page\n", n + 1);
    assert!(second.content.contains(&start), "it goes on where the first part ended");
    assert!(second.content.len() > 20_000 && second.content.len() <= 25_000, "{}", second.content.len());

    let found = read(json!({"find": "LINE 9000 of"})).await;
    assert!(found.content.contains("Found: `LINE 9000 of` at character ") && !found.is_error, "{}", found.content);
    assert!(found.content.contains("\nline 9000 of a long page\n") && found.content.len() <= 12_000);
    let nowhere = read(json!({"find": "prices"})).await;
    assert!(!nowhere.is_error, "the page was read, and does not say it: that is an answer");
    assert!(nowhere.content.contains("nowhere in the page's text"), "{}", nowhere.content);
}

#[tokio::test]
async fn urls_that_are_not_web_pages_are_refused_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let reg = Registry::standard();
    for (url, want) in [
        ("file:///etc/passwd", "only http and https"),
        ("http://user:pw@example.org/", "never send credentials"),
        ("http://127.0.0.1:7300/", "local or private"),
        ("http://169.254.169.254/latest/meta-data", "local or private"),
        ("not a url", "not a valid URL"),
    ] {
        let out = fetch(&reg, &ctx, url).await;
        assert!(out.is_error && out.content.contains(want), "{url}: {}", out.content);
    }
    let out = reg.run("browse", json!({"url": "ftp://example.org/"}), &ctx).await;
    assert!(out.is_error && out.content.contains("only http and https"), "{}", out.content);
    let bad = json!({"url": "https://example.org/", "actions": [{"click": "a", "wait_ms": 1}]});
    let out = reg.run("browse", bad, &ctx).await;
    assert!(out.is_error && out.content.contains("exactly one"), "{}", out.content);
    let bad = json!({"url": "https://example.org/", "actions": [{"captcha": "handoff"}]});
    let out = reg.run("browse", bad, &ctx).await;
    assert!(out.is_error && out.content.contains("\"auto\" or \"solve\""), "{}", out.content);
    assert!(out.content.contains(r#"browse with only {"help": true} explains"#), "{}", out.content);
    let help = reg.run("browse", json!({"help": true}), &ctx).await;
    assert!(!help.is_error && help.content.contains("click_ax") && help.content.len() < 4000, "{}", help.content);
    // A good call outside a sandbox: the browser, which has no sandbox of its own, never starts.
    let out = reg.run("browse", json!({"url": "https://example.org/"}), &ctx).await;
    assert!(out.is_error && out.content.contains("only in an agent's sandbox"), "{}", out.content);
}
