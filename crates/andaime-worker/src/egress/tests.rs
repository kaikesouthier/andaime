//! The proxy over TCP, so these run on any system: a client reaches what its profile allows
//! and nothing else, within the limits.

use super::*;
use async_trait::async_trait;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

/// Answers lookups from a table and records them.
#[derive(Debug, Default)]
struct Table {
    names: HashMap<String, Vec<IpAddr>>,
    asked: Mutex<Vec<String>>,
}

impl Table {
    fn with(name: &str, ip: IpAddr) -> Self {
        Self { names: HashMap::from([(name.to_owned(), vec![ip])]), asked: Mutex::default() }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Resolve for Table {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        self.asked.lock().unwrap().push(host.to_owned());
        let ips = self.names.get(host).ok_or_else(|| std::io::Error::other("no such name"))?;
        Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
    }
}

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// A server that echoes what it gets, on each connection, until the client closes.
async fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    addr
}

/// A web server that answers one request per connection with the head it got as the body.
async fn web_server() -> SocketAddr {
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).await.unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", head.len());
                let _ = s.write_all(reply.as_bytes()).await;
                let _ = s.write_all(&head).await;
            });
        }
    });
    addr
}

fn profile(name: &str, allow: &[&str]) -> EgressProfile {
    EgressProfile { name: name.into(), allow: allow.iter().map(|&r| r.to_owned()).collect() }
}

/// A proxy for agent `a` with `profile`, on a local TCP port.
async fn proxy_with(egress: &Egress, profile: &EgressProfile) -> SocketAddr {
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    egress.serve_on("a", profile, listener).unwrap();
    addr
}

fn limits() -> EgressLimits {
    EgressLimits { connect_timeout: Duration::from_secs(5), ..EgressLimits::default() }
}

/// Sends `request` and reads until the proxy closes.
async fn exchange(proxy: SocketAddr, request: &[u8]) -> String {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(request).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    String::from_utf8_lossy(&out).into_owned()
}

/// Opens a tunnel to `target`; returns the stream after the proxy's answer, or the answer.
async fn tunnel(proxy: SocketAddr, target: &str) -> Result<TcpStream, String> {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte).await.unwrap() == 0 {
            break;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    if head.starts_with("HTTP/1.1 200 ") {
        Ok(s)
    } else {
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest).await;
        Err(head + &String::from_utf8_lossy(&rest))
    }
}

async fn echoes(s: &mut TcpStream, text: &[u8]) {
    s.write_all(text).await.unwrap();
    let mut got = vec![0u8; text.len()];
    s.read_exact(&mut got).await.unwrap();
    assert_eq!(got, text);
}

#[tokio::test]
async fn a_client_reaches_an_allowed_host_and_is_refused_the_rest() {
    let server = echo_server().await;
    let egress = Egress::new(Path::new("unused"), limits());
    let proxy = proxy_with(&egress, &profile("builders", &[&server.to_string()])).await;
    egress.begin_call("a");

    let mut s = tunnel(proxy, &server.to_string()).await.unwrap();
    echoes(&mut s, b"hello through the tunnel").await;
    drop(s);

    // Another port of the same address, and a name: not in the profile.
    let other = format!("127.0.0.1:{}", server.port().wrapping_add(1).max(1));
    let refused = tunnel(proxy, &other).await.unwrap_err();
    assert!(refused.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{refused}");
    assert!(refused.contains("X-Andaime-Egress: blocked"), "{refused}");
    assert!(refused.contains("the network profile `builders` does not allow it"), "{refused}");
    let refused = tunnel(proxy, "example.com:443").await.unwrap_err();
    assert!(refused.starts_with("HTTP/1.1 403 "), "{refused}");
    let _ = tunnel(proxy, "example.com:443").await.unwrap_err();

    let call = egress.end_call("a").unwrap();
    assert_eq!((call.profile.as_str(), call.allowed, call.blocked), ("builders", 1, 3));
    assert_eq!(call.blocked_hosts, [other, "example.com:443".to_owned()], "each refused destination once");
    assert_eq!(egress.usage_of("a"), Some(EgressTotals { allowed: 1, blocked: 3 }));
    assert_eq!(egress.totals(), EgressTotals { allowed: 1, blocked: 3 });
    // Requests outside a call count in all, not in a call.
    let _ = tunnel(proxy, "example.com:443").await.unwrap_err();
    assert_eq!(egress.end_call("a").unwrap().blocked, 0);
    assert_eq!(egress.totals().blocked, 4);
    assert_eq!(egress.end_call("nobody"), None);
    egress.close().await;
}

#[tokio::test]
async fn plain_http_is_forwarded_to_the_allowed_host_only() {
    let server = web_server().await;
    let egress = Egress::new(Path::new("unused"), limits());
    let proxy = proxy_with(&egress, &profile("web", &[&server.to_string()])).await;
    let request = format!(
        "GET http://{server}/simple?q=1 HTTP/1.1\r\nHost: elsewhere.example\r\nProxy-Connection: keep-alive\r\n\
         Proxy-Authorization: Basic c2VjcmV0\r\nUser-Agent: curl\r\n\r\n"
    );
    let answer = exchange(proxy, request.as_bytes()).await;
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert_eq!(
        body,
        format!("GET /simple?q=1 HTTP/1.1\r\nHost: {server}\r\nUser-Agent: curl\r\nConnection: close\r\n\r\n"),
        "origin-form, the URL's host, no hop-by-hop fields"
    );

    let answer = exchange(proxy, b"GET http://example.org/ HTTP/1.1\r\nHost: example.org\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    let answer = exchange(proxy, format!("GET https://{server}/ HTTP/1.1\r\n\r\n").as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 400 ") && answer.contains("CONNECT"), "{answer}");
    egress.close().await;
}

#[tokio::test]
async fn names_are_resolved_only_when_allowed_and_must_lead_to_public_addresses() {
    let server = echo_server().await;
    let port = server.port();
    let table = Arc::new(Table::with("repo.example", LOCAL));
    let egress = Egress::with_resolver(Path::new("unused"), limits(), table.clone());
    let proxy = proxy_with(&egress, &profile("p", &[&format!("repo.example:{port}")])).await;

    let refused = tunnel(proxy, "blocked.example:443").await.unwrap_err();
    assert!(refused.starts_with("HTTP/1.1 403 "), "{refused}");
    assert!(table.asked().is_empty(), "a name the profile does not allow is never looked up");

    // Allowed, but it leads to this machine.
    let refused = tunnel(proxy, &format!("repo.example:{port}")).await.unwrap_err();
    assert!(refused.starts_with("HTTP/1.1 403 ") && refused.contains("no public address"), "{refused}");
    assert_eq!(table.asked(), ["repo.example"]);
    // Its address, written out, is not allowed either.
    assert!(tunnel(proxy, &server.to_string()).await.unwrap_err().starts_with("HTTP/1.1 403 "));
    egress.close().await;

    // Where the worker allows private addresses (tests), the name leads to the server.
    let egress = Egress::with_resolver(Path::new("unused"), limits(), table.clone()).allowing_private_names();
    let proxy = proxy_with(&egress, &profile("p", &[&format!("Repo.Example.:{port}")])).await;
    let mut s = tunnel(proxy, &format!("REPO.example:{port}")).await.unwrap();
    echoes(&mut s, b"by name").await;
    drop(s);
    // A name that does not resolve: allowed, then a gateway error.
    let egress2 = Egress::with_resolver(Path::new("unused"), limits(), Arc::new(Table::default()));
    let proxy2 = proxy_with(&egress2, &profile("p", &["missing.example"])).await;
    let failed = tunnel(proxy2, "missing.example:443").await.unwrap_err();
    assert!(failed.starts_with("HTTP/1.1 502 ") && failed.contains("X-Andaime-Egress: error"), "{failed}");
    assert_eq!(egress2.totals(), EgressTotals { allowed: 1, blocked: 0 });
    egress.close().await;
    egress2.close().await;
}

#[tokio::test]
async fn an_oversized_or_malformed_head_is_refused() {
    let egress = Egress::new(Path::new("unused"), EgressLimits { max_head_bytes: 1024, max_headers: 4, ..limits() });
    let proxy = proxy_with(&egress, &profile("p", &["example.com"])).await;
    let big = format!("GET http://example.com/ HTTP/1.1\r\nX-Big: {}\r\n\r\n", "a".repeat(2000));
    let answer = exchange(proxy, big.as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");
    // Never ending: refused once past the limit, not read forever.
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(format!("GET http://example.com/ HTTP/1.1\r\nX: {}", "b".repeat(4096)).as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    assert!(out.starts_with(b"HTTP/1.1 431 "), "{}", String::from_utf8_lossy(&out));
    let many = format!("GET http://example.com/ HTTP/1.1\r\n{}\r\n", "A: b\r\n".repeat(5));
    assert!(exchange(proxy, many.as_bytes()).await.starts_with("HTTP/1.1 431 "));
    let answer = exchange(proxy, b"GET http://example.com/ HTTP/1.1\nHost: x\n\n\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    assert_eq!(egress.totals(), EgressTotals::default(), "nothing was decided");
    egress.close().await;
}

#[tokio::test]
async fn a_slow_head_and_an_idle_tunnel_are_closed() {
    let server = echo_server().await;
    let short = Duration::from_millis(300);
    let egress =
        Egress::new(Path::new("unused"), EgressLimits { head_timeout: short, idle_timeout: short, ..limits() });
    let proxy = proxy_with(&egress, &profile("p", &[&server.to_string()])).await;

    let started = Instant::now();
    let answer = exchange(proxy, b"CONNECT 127.0.0.1:1 HTTP/1.1\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
    assert!(started.elapsed() >= short);

    let mut s = tunnel(proxy, &server.to_string()).await.unwrap();
    echoes(&mut s, b"busy").await;
    let started = Instant::now();
    let mut rest = Vec::new();
    // The proxy closes the tunnel once nothing moved for the idle timeout.
    let read = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut rest)).await;
    assert!(matches!(read, Ok(Ok(0))), "{read:?}");
    assert!(started.elapsed() >= short);
    egress.close().await;
}

#[tokio::test]
async fn connections_past_the_limit_are_refused_until_one_ends() {
    let server = echo_server().await;
    let egress = Egress::new(Path::new("unused"), EgressLimits { per_agent: 2, ..limits() });
    let proxy = proxy_with(&egress, &profile("p", &[&server.to_string()])).await;
    let mut first = tunnel(proxy, &server.to_string()).await.unwrap();
    let mut second = tunnel(proxy, &server.to_string()).await.unwrap();
    let answer = exchange(proxy, format!("CONNECT {server} HTTP/1.1\r\n\r\n").as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 503 ") && answer.contains("at most 2"), "{answer}");
    echoes(&mut first, b"still open").await;
    echoes(&mut second, b"also").await;
    drop(first);
    // Its slot comes back once the proxy sees the end: retry until then.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut third = loop {
        match tunnel(proxy, &server.to_string()).await {
            Ok(s) => break s,
            Err(answer) if answer.starts_with("HTTP/1.1 503 ") && Instant::now() < deadline => {
                tokio::task::yield_now().await;
            }
            Err(answer) => panic!("{answer}"),
        }
    };
    echoes(&mut third, b"third").await;
    egress.close().await;
}

#[tokio::test]
async fn a_new_profile_applies_to_the_next_connection_and_stopping_ends_them_all() {
    let server = echo_server().await;
    let egress = Egress::new(Path::new("unused"), limits());
    let proxy = proxy_with(&egress, &profile("open", &[&server.to_string()])).await;
    let mut open = tunnel(proxy, &server.to_string()).await.unwrap();

    egress.serve("a", &profile("closed", &["example.com"])).unwrap();
    assert_eq!(egress.profile_of("a").as_deref(), Some("closed"));
    let refused = tunnel(proxy, &server.to_string()).await.unwrap_err();
    assert!(refused.contains("`closed`"), "{refused}");
    echoes(&mut open, b"a tunnel made before keeps going").await;

    let bad = egress.serve("a", &profile("bad", &["*"])).unwrap_err();
    assert!(matches!(bad, EgressError::Profile(_)), "{bad}");
    assert_eq!(egress.profile_of("a").as_deref(), Some("closed"), "a bad profile changes nothing");

    egress.stop("a");
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), open.read_to_end(&mut rest)).await;
    assert!(matches!(read, Ok(Ok(0))), "{read:?}");
    assert_eq!(egress.profile_of("a"), None);
    egress.close().await;
}

#[tokio::test]
async fn a_call_counts_from_its_start_even_when_the_proxy_starts_during_it() {
    let egress = Egress::new(Path::new("unused"), limits());
    egress.begin_call("a");
    // The first call of an agent starts its proxy: its container is made during the call.
    let proxy = proxy_with(&egress, &profile("p", &["example.com"])).await;
    let _ = tunnel(proxy, "example.org:443").await.unwrap_err();
    let call = egress.end_call("a").unwrap();
    assert_eq!((call.blocked, call.blocked_hosts), (1, vec!["example.org:443".to_owned()]));
    // A call whose proxy never started reports nothing, and leaves nothing behind.
    egress.begin_call("b");
    assert_eq!(egress.end_call("b"), None);
    assert!(egress.calls().is_empty());
    egress.close().await;
}

#[tokio::test]
async fn a_closed_proxy_serves_no_one() {
    let egress = Egress::new(Path::new("unused"), limits());
    egress.close().await;
    assert!(matches!(egress.serve("a", &profile("p", &["example.com"])), Err(EgressError::Closed)));
}

#[test]
fn an_agents_folder_is_short_and_stable() {
    let egress = Egress::new(Path::new("data"), limits());
    let dir = egress.dir_of("builder-1");
    assert_eq!(dir, egress.dir_of("builder-1"));
    assert_ne!(dir, egress.dir_of("builder-2"));
    assert_eq!(dir.parent(), Some(Path::new("data").join(EGRESS_DIR).as_path()));
    assert_eq!(dir.file_name().unwrap().len(), 16);
}

#[cfg(unix)]
#[tokio::test]
async fn an_agents_socket_reaches_its_proxy() {
    use std::os::unix::fs::PermissionsExt as _;
    let data = tempfile::tempdir().unwrap();
    let server = echo_server().await;
    let egress = Egress::new(data.path(), limits());
    let dir = egress.serve("a", &profile("p", &[&server.to_string()])).unwrap();
    assert_eq!(dir, egress.dir_of("a"));
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o755);
    let socket = dir.join(SOCKET);
    assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o666);
    // Served again: the same folder.
    assert_eq!(egress.serve("a", &profile("p", &[&server.to_string()])).unwrap(), dir);

    let mut s = tokio::net::UnixStream::connect(&socket).await.unwrap();
    s.write_all(format!("CONNECT {server} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
    let mut head = [0u8; 39];
    s.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200 Connection established\r\n\r\n");
    s.write_all(b"unix").await.unwrap();
    let mut got = [0u8; 4];
    s.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"unix");

    egress.stop("a");
    assert!(!dir.exists(), "stopping removes the folder");
    egress.close().await;
}
