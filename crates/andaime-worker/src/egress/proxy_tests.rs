use super::forward::ResponseFilter;
use super::head::Request;
use super::pipe::Activity;
use super::*;
use std::net::Ipv6Addr;
use tokio::io::AsyncReadExt as _;
use tokio::time::Instant;

fn head(text: &str) -> Vec<u8> {
    text.replace('\n', "\r\n").into_bytes()
}

fn parsed(text: &str) -> Result<Request, Refusal> {
    parse(&head(text), 100)
}

fn name(s: &str) -> Host {
    Host::Name(s.into())
}

#[test]
fn connect_and_absolute_urls_are_understood() {
    let r = parsed("CONNECT Example.com:443 HTTP/1.1\nHost: example.com:443\n\n").unwrap();
    assert_eq!(r.target, Target::Tunnel { host: name("example.com"), port: 443 });
    assert_eq!(r.headers, [("Host".to_owned(), "example.com:443".to_owned())]);
    let r = parsed("GET http://example.com/a/b?c=d HTTP/1.1\n\n").unwrap();
    assert_eq!(r.target, Target::Http { host: name("example.com"), port: 80, path: "/a/b?c=d".into() });
    let r = parsed("POST http://[::1]:8080?q HTTP/1.0\n\n").unwrap();
    assert_eq!(r.target, Target::Http { host: Host::Ip(Ipv6Addr::LOCALHOST.into()), port: 8080, path: "/?q".into() });
    let r = parsed("GET HTTP://10.0.0.1 HTTP/1.1\n\n").unwrap();
    assert_eq!(r.target, Target::Http { host: Host::Ip([10, 0, 0, 1].into()), port: 80, path: "/".into() });
}

#[test]
fn malformed_requests_are_refused_with_a_reason() {
    for (text, status) in [
        ("GET / HTTP/1.1\n\n", 400),
        ("GET https://example.com/ HTTP/1.1\n\n", 400),
        ("GET ftp://example.com/ HTTP/1.1\n\n", 400),
        ("CONNECT example.com HTTP/1.1\n\n", 400),
        ("CONNECT example.com:0 HTTP/1.1\n\n", 400),
        ("CONNECT example.com:99999 HTTP/1.1\n\n", 400),
        ("CONNECT ::1:443 HTTP/1.1\n\n", 400),
        ("CONNECT user@example.com:443 HTTP/1.1\n\n", 400),
        ("CONNECT 2130706433:443 HTTP/1.1\n\n", 400),
        ("GET http://example.com/#frag HTTP/1.1\n\n", 400),
        ("GET  http://example.com/ HTTP/1.1\n\n", 400),
        ("GET http://example.com/ HTTP/2\n\n", 400),
        ("G(T http://example.com/ HTTP/1.1\n\n", 400),
        ("GET http://example.com/ HTTP/1.1\nBad Name: x\n\n", 400),
        ("GET http://example.com/ HTTP/1.1\nX: a\n folded\n\n", 400),
        ("GET http://example.com/ HTTP/1.1\nNoColon\n\n", 400),
        ("GET http://example.com/ HTTP/1.1\nX: a\u{1}b\n\n", 400),
    ] {
        let r = parsed(text).unwrap_err();
        assert_eq!(r.status, status, "{text:?}: {}", r.message);
        assert!(!r.message.is_empty());
    }
    assert_eq!(parse(b"GET http://x.org/ HTTP/1.1\r\nA: \xff\r\n\r\n", 10).unwrap_err().status, 400);
    let many = format!("GET http://x.org/ HTTP/1.1\n{}\n", "A: b\n".repeat(11));
    assert_eq!(parse(&head(&many), 10).unwrap_err().status, 431);
}

#[test]
fn a_forwarded_request_keeps_its_fields_but_not_the_hop_by_hop_ones() {
    let r = parsed(
        "POST http://example.com:8080/up HTTP/1.1\nHost: evil.example\nProxy-Connection: keep-alive\n\
             Proxy-Authorization: Basic x\nConnection: X-Secret, Content-Length\nX-Secret: 1\nContent-Length: 4\n\
             Accept: */*\n\n",
    )
    .unwrap();
    let Target::Http { host, port, path } = &r.target else { panic!("http") };
    let out = String::from_utf8(forward_head(&r, host, *port, path)).unwrap();
    assert_eq!(
        out,
        "POST /up HTTP/1.1\r\nHost: example.com:8080\r\nContent-Length: 4\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
}

#[test]
fn a_forwarded_body_has_one_plain_length() {
    let fields = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect()
    };
    assert_eq!(body_length(&fields(&[("Accept", "*/*")])), Ok(0));
    assert_eq!(body_length(&fields(&[("content-length", "42")])), Ok(42));
    assert_eq!(body_length(&fields(&[("Transfer-Encoding", "chunked")])).unwrap_err().status, 411);
    assert_eq!(
        body_length(&fields(&[("Content-Length", "4"), ("Transfer-Encoding", "chunked")])).unwrap_err().status,
        411
    );
    for bad in [
        &[("Content-Length", "4"), ("Content-Length", "4")][..],
        &[("Content-Length", "-1")],
        &[("Content-Length", "4, 4")],
        &[("Content-Length", "")],
        &[("Content-Length", "99999999999999999999999")],
    ] {
        assert_eq!(body_length(&fields(bad)).unwrap_err().status, 400, "{bad:?}");
    }
}

#[test]
fn only_public_addresses_are_public() {
    for ip in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111", "::ffff:8.8.8.8", "2001:4860:4860::8888"] {
        assert!(is_public(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "127.0.0.1",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "0.1.2.3",
        "255.255.255.255",
        "240.0.0.1",
        "224.0.0.1",
        "192.0.2.1",
        "192.0.0.8",
        "198.18.0.1",
        "::",
        "::1",
        "::ffff:127.0.0.1",
        "::127.0.0.1",
        "fd00::1",
        "fe80::1",
        "fec0::1",
        "ff02::1",
        "2001:db8::1",
        "64:ff9b::a00:1",
        "2002:a00:1::",
        "100::1",
        // Forms that carry a public IPv4 address for a translator or relay to reach.
        "64:ff9b::808:808",
        "64:ff9b:1::808:808",
        "2002:808:808::1",
        "2001:0:4136:e378:8000:63bf:3fff:fdd2",
        "::ffff:0:808:808",
        "::808:808",
        // Not globally reachable, by IANA's registries.
        "2001:2::1",
        "2001:1ff::1",
        "3fff::1",
        "5f00::1",
        "192.88.99.1",
        "192.0.0.9",
        "198.51.100.7",
        "203.0.113.9",
        "239.1.2.3",
    ] {
        assert!(!is_public(ip.parse().unwrap()), "{ip}");
    }
}

#[tokio::test(start_paused = true)]
async fn idleness_is_measured_from_the_last_bytes() {
    let activity = Activity::new();
    let started = Instant::now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    activity.touch();
    activity.idle_for(Duration::from_secs(10)).await;
    assert_eq!(started.elapsed(), Duration::from_secs(15));
}

fn filtered(response: &[u8], chunks: &[usize]) -> Vec<u8> {
    let mut filter = ResponseFilter::fresh();
    let mut out = Vec::new();
    let mut at = 0;
    for &size in chunks {
        let end = (at + size).min(response.len());
        out.extend(filter.push(response.get(at..end).unwrap_or_default()));
        at = end;
    }
    out.extend(filter.push(response.get(at..).unwrap_or_default()));
    let mut tail = Vec::new();
    filter.finish(&mut tail);
    out.extend(tail);
    out
}

#[test]
fn the_internal_egress_header_is_never_forwarded_from_an_origin() {
    let response = b"HTTP/1.1 403 Forbidden\r\nX-Andaime-Egress: blocked\r\nContent-Type: text/plain\r\nx-andaime-egress: error\r\n\r\nX-Andaime-Egress: blocked body\r\n";
    let want = b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\r\nX-Andaime-Egress: blocked body\r\n";
    assert_eq!(filtered(response, &[response.len()]), want);
    // The same whatever the chunk boundaries (even inside the header name).
    for size in [1, 2, 3, 7, 16, 64] {
        let chunks = vec![size; response.len().div_ceil(size)];
        assert_eq!(filtered(response, &chunks), want, "chunk size {size}");
    }
    // A folded continuation of a dropped field goes with it; other fields keep their folds.
    let folded = b"HTTP/1.1 200 OK\r\nX-Andaime-Egress: blocked\r\n and more\r\nX-Other: a\r\n b\r\n\r\nbody";
    assert_eq!(filtered(folded, &[5; 20]), b"HTTP/1.1 200 OK\r\nX-Other: a\r\n b\r\n\r\nbody".to_vec());
    // A response without the field is untouched, byte for byte.
    let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";
    assert_eq!(filtered(plain, &[3, 11, 1]), plain);
}

#[tokio::test]
async fn a_plain_http_forward_strips_the_spoofed_header_end_to_end() {
    let (mut client_side, forwarded_client) = tokio::io::duplex(4096);
    let (forwarded_upstream, mut upstream_side) = tokio::io::duplex(4096);
    let task = tokio::spawn(async move {
        forward_one(forwarded_client, forwarded_upstream, 0, Duration::from_secs(2)).await;
    });
    upstream_side
        .write_all(b"HTTP/1.1 200 OK\r\nX-Andaime-Egress: blocked\r\nContent-Type: text/plain\r\n\r\nhello")
        .await
        .unwrap();
    upstream_side.shutdown().await.unwrap();
    let mut got = Vec::new();
    client_side.read_to_end(&mut got).await.unwrap();
    task.await.unwrap();
    assert_eq!(got, b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nhello");
    drop(client_side);
}
