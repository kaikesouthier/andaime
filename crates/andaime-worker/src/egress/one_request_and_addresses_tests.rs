//! A forwarded connection carries the one request that was checked, and a name leads only to
//! globally reachable addresses that are not the worker's own.

use super::*;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// IANA's special-purpose registries mark these "not globally reachable": the local-use NAT64
/// prefix (RFC 8215), which a site's translator maps onto its own IPv4 network (here 10.0.0.1
/// and 127.0.0.1), and the IPv6 benchmarking block. An allowed name whose AAAA record points
/// there would reach the worker's private network through a site NAT64.
#[test]
fn translated_and_non_global_ipv6_addresses_are_not_public() {
    for ip in ["64:ff9b:1::a00:1", "64:ff9b:1::7f00:1", "2001:2::1"] {
        let ip: IpAddr = ip.parse().unwrap();
        assert!(!proxy::is_public(ip), "{ip} is treated as public");
    }
}

/// A server that keeps everything it is sent on its first connection, until the client side
/// ends or two seconds pass.
async fn recording_server() -> (SocketAddr, tokio::sync::oneshot::Receiver<String>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut got)).await;
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
        let _ = tx.send(String::from_utf8_lossy(&got).into_owned());
    });
    (addr, rx)
}

async fn proxy_for(server: SocketAddr) -> (Egress, SocketAddr) {
    let egress = Egress::new(Path::new("unused"), EgressLimits::default());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let profile = EgressProfile { name: "p".into(), allow: vec![server.to_string()] };
    egress.serve_on("a", &profile, listener).unwrap();
    (egress, proxy)
}

/// Sends `request`, closes the sending side, and reads the answer.
async fn send(proxy: SocketAddr, request: &[u8]) -> String {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(request).await.unwrap();
    s.shutdown().await.unwrap();
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut answer)).await;
    String::from_utf8_lossy(&answer).into_owned()
}

/// A second, pipelined request with another `Host` must never reach the host: on a shared
/// address (a CDN serving an allowed name) it would reach any other site there.
#[tokio::test]
async fn only_the_checked_request_reaches_the_host() {
    let (server, received) = recording_server().await;
    let (egress, proxy) = proxy_for(server).await;
    let request = format!(
        "GET http://{server}/first HTTP/1.1\r\nHost: {server}\r\n\r\n\
         GET /second HTTP/1.1\r\nHost: other-site.example\r\n\r\n"
    );
    let answer = send(proxy, request.as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 200 OK") && answer.ends_with("ok"), "{answer}");
    let seen = received.await.unwrap();
    assert!(seen.contains("GET /first "), "{seen}");
    assert!(!seen.contains("other-site.example"), "a second request went to the host unchecked:\n{seen}");
    egress.close().await;
}

/// The body goes through as its `Content-Length` says, the bytes after it do not.
#[tokio::test]
async fn a_request_body_goes_through_and_nothing_after_it() {
    let (server, received) = recording_server().await;
    let (egress, proxy) = proxy_for(server).await;
    let request = format!(
        "POST http://{server}/up HTTP/1.1\r\nContent-Length: 5\r\n\r\nhelloPOST /smuggled HTTP/1.1\r\nHost: x\r\n\r\n"
    );
    let answer = send(proxy, request.as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    let seen = received.await.unwrap();
    assert!(seen.ends_with("\r\n\r\nhello"), "{seen:?}");
    assert!(!seen.contains("smuggled"), "{seen}");
    // A chunked body, whose end the proxy would have to parse, is refused before anything.
    let chunked =
        format!("POST http://{server}/up HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n");
    let answer = send(proxy, chunked.as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 411 Length Required"), "{answer}");
    assert_eq!(egress.totals(), EgressTotals { allowed: 1, blocked: 0 }, "the refused request was not counted");
    egress.close().await;
}

/// Resolves every name to one address.
#[derive(Debug)]
struct To(IpAddr);

#[async_trait::async_trait]
impl Resolve for To {
    async fn resolve(&self, _host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::new(self.0, port)])
    }
}

/// A public address that is the worker's own reaches its own services: refused for names.
#[tokio::test]
async fn a_name_never_leads_to_the_workers_own_address() {
    let own: IpAddr = "93.184.216.34".parse().unwrap();
    let mut egress = Egress::with_resolver(Path::new("unused"), EgressLimits::default(), Arc::new(To(own)));
    egress.own = Arc::new(HashSet::from([own]));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let profile = EgressProfile { name: "p".into(), allow: vec!["worker.example".into()] };
    egress.serve_on("a", &profile, listener).unwrap();
    let answer = send(proxy, b"CONNECT worker.example:443 HTTP/1.1\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 403 ") && answer.contains("no public address"), "{answer}");
    egress.close().await;
}

#[test]
fn the_workers_own_addresses_are_read_from_the_kernels_tables() {
    let fib_trie = "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 0.0.0.0\n        /0 universe UNICAST\n     \
                    +-- 10.0.0.0/24 2 0 2\n        |-- 10.0.0.0\n           /24 link UNICAST\n        \
                    |-- 10.0.0.5\n           /32 host LOCAL\n        |-- 10.0.0.255\n           \
                    /32 link BROADCAST\nLocal:\n  +-- 127.0.0.0/8 2 0 2\n     |-- 127.0.0.1\n        \
                    /32 host LOCAL\n     |-- 93.184.216.34\n        /32 host LOCAL\n";
    let v4: HashSet<IpAddr> = ["10.0.0.5", "127.0.0.1", "93.184.216.34"].map(|ip| ip.parse().unwrap()).into();
    assert_eq!(local_v4(fib_trie), v4);
    let if_inet6 = "00000000000000000000000000000001 01 80 10 80       lo\n\
                    2a0104f8c0c00a120000000000000001 02 40 00 80     eth0\nbad line\n";
    let v6: HashSet<IpAddr> = ["::1", "2a01:4f8:c0c0:a12::1"].map(|ip| ip.parse().unwrap()).into();
    assert_eq!(local_v6(if_inet6), v6);
    #[cfg(target_os = "linux")]
    assert!(own_addresses().contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
}

#[cfg(unix)]
#[tokio::test]
async fn the_folders_an_earlier_run_left_are_removed_at_start() {
    let data = tempfile::tempdir().unwrap();
    let stale = data.path().join(EGRESS_DIR).join("0123456789abcdef");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join(SOCKET), "").unwrap();
    let egress = Egress::new(data.path(), EgressLimits::default());
    egress.remove_stale_dirs();
    assert!(!data.path().join(EGRESS_DIR).exists());
    egress.remove_stale_dirs();
    egress.close().await;
}
