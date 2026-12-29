use super::*;
use hyper::HeaderMap;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// What the relay at `base` answers to `request`, without a controller behind it.
async fn ask(base: &str, request: &str) -> String {
    let at = base.strip_prefix("http://").unwrap();
    let mut stream = tokio::net::TcpStream::connect(at).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer
}

#[test]
fn the_bridge_is_what_docker_says_it_is() {
    let usual = Bridge::parse(r#"[{"Subnet":"172.17.0.0/16","Gateway":"172.17.0.1"}]"#).unwrap();
    assert_eq!((usual.gateway, usual.bits), (Ipv4Addr::new(172, 17, 0, 1), 16));
    let mixed = r#"[{"Subnet":"fd00::/64","Gateway":"fd00::1"},{"Subnet":"10.200.4.0/22"}]"#;
    let mixed = Bridge::parse(mixed).unwrap();
    assert_eq!(mixed.gateway, Ipv4Addr::new(10, 200, 4, 1), "the first address where none is named");
    for bad in ["", "null", "[]", r#"[{"Subnet":"fd00::/64"}]"#, r#"[{"Subnet":"0.0.0.0/0"}]"#] {
        assert!(Bridge::parse(bad).is_err(), "{bad}");
    }
    let elsewhere = r#"[{"Subnet":"172.17.0.0/16","Gateway":"192.0.2.1"}]"#;
    assert!(Bridge::parse(elsewhere).is_err(), "a gateway outside its own network");
}

#[test]
fn only_this_machine_and_its_containers_are_callers() {
    let bridge = Bridge::parse(r#"[{"Subnet":"172.17.0.0/16","Gateway":"172.17.0.1"}]"#).unwrap();
    let on_bridge = Callers::Bridge(bridge);
    for (ip, good) in [
        ("172.17.0.1", true),
        ("172.17.3.9", true),
        ("::ffff:172.17.3.9", true),
        ("172.18.0.2", false),
        ("192.0.2.7", false),
        ("127.0.0.1", false),
        ("fd00::2", false),
    ] {
        assert_eq!(on_bridge.admit(ip.parse().unwrap()), good, "{ip}");
    }
    assert!(Callers::Loopback.admit("127.0.0.1".parse().unwrap()));
    assert!(!Callers::Loopback.admit("172.17.0.2".parse().unwrap()));
}

#[test]
fn only_an_address_of_a_call_is_passed_on() {
    let to = |uri: &str| addressed(&uri.parse().unwrap()).map(|u| u.to_string());
    assert_eq!(to("/x_1.code/api/v1/a%20b?c=d").unwrap(), "/v1/service/x_1.code/api/v1/a%20b?c=d");
    assert_eq!(to("/x_1.code/api").unwrap(), "/v1/service/x_1.code/api");
    // The path stays as it came: the controller decides about it.
    assert_eq!(to("/x_1.code/api/../../git/x").unwrap(), "/v1/service/x_1.code/api/../../git/x");
    for bad in ["/", "/x_1.code", "/x_1.code/", "/x%5f1/api/", "/x_1.code/Api/", "/../git/x", "http://h/x_1.c/api", "*"]
    {
        assert_eq!(to(bad), None, "{bad}");
    }
}

#[test]
fn the_egress_proxy_knows_what_is_for_the_relay() {
    let given = |line: &str| {
        let head = format!("{line}\r\nHost: x\r\n\r\n");
        for_the_relay(head.as_bytes()).map(|h| String::from_utf8(h).unwrap())
    };
    let want = "GET /x_1.code/api/v1?a=b HTTP/1.1\r\nHost: x\r\n\r\n";
    assert_eq!(given("GET /x_1.code/api/v1?a=b HTTP/1.1").unwrap(), want);
    assert_eq!(given("GET http://127.0.0.1:3128/x_1.code/api/v1?a=b HTTP/1.1").unwrap(), want);
    for other in [
        "GET / HTTP/1.1",
        "GET http://example.com/x_1.code/api HTTP/1.1",
        "GET http://127.0.0.1:80/x_1.code/api HTTP/1.1",
        "CONNECT example.com:443 HTTP/1.1",
    ] {
        assert_eq!(given(other), None, "{other}");
    }
}

#[test]
fn what_is_about_the_connection_stays_behind() {
    let mut headers = HeaderMap::new();
    for (name, value) in
        [("connection", "close, x-hop, Content-Length"), ("x-hop", "1"), ("content-length", "3"), ("accept", "a")]
    {
        headers.insert(name, HeaderValue::from_static(value));
    }
    without_connection(&mut headers);
    let mut left: Vec<&str> = headers.keys().map(hyper::header::HeaderName::as_str).collect();
    left.sort_unstable();
    assert_eq!(left, ["accept", "content-length"]);
}

#[tokio::test]
async fn it_listens_on_loopback_once_and_answers_in_json() {
    let dir = tempfile::tempdir().unwrap();
    let relay = Relay::new("127.0.0.1:1", 0, dir.path());
    let base = relay.on_loopback().await.unwrap();
    assert!(base.starts_with("http://127.0.0.1:"), "{base}");
    assert_eq!(relay.on_loopback().await.unwrap(), base);

    let nowhere = ask(&base, "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(nowhere.starts_with("HTTP/1.1 404 ") && nowhere.contains(r#""from":"andaime""#), "{nowhere}");
    let absolute = "GET http://example.com/x_1.code/api/v1 HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n";
    assert!(ask(&base, absolute).await.starts_with("HTTP/1.1 404 "), "it is no proxy");
    let early = ask(&base, "GET /x_1.code/api/v1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(early.starts_with("HTTP/1.1 503 ") && early.contains("not connected yet"), "{early}");

    relay.close().await;
    assert!(tokio::net::TcpStream::connect(base.strip_prefix("http://").unwrap()).await.is_err());
    assert!(matches!(relay.on_loopback().await, Err(RelayError::Closed)));
}

#[tokio::test(start_paused = true)]
async fn an_upload_may_take_as_long_as_it_moves() {
    let (minute, moved) = (Duration::from_secs(60), Moved::now());
    let upload = async {
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_secs(50)).await;
            *moved.0.lock().unwrap() = Instant::now();
        }
        tokio::time::sleep(Duration::from_secs(50)).await;
        "answered"
    };
    assert_eq!(moved.wait(upload, minute).await, Some("answered"), "300 s, never 60 without a piece");
    let begun = Instant::now();
    *moved.0.lock().unwrap() = begun;
    assert_eq!(moved.wait(std::future::pending::<()>(), minute).await, None);
    assert_eq!(begun.elapsed(), minute);
}

#[tokio::test]
async fn a_connection_begins_with_what_was_read_of_it() {
    let (mut far, near) = tokio::io::duplex(64);
    far.write_all(b" world").await.unwrap();
    drop(far);
    let mut text = String::new();
    Rewound { first: b"hello".to_vec(), rest: near }.read_to_string(&mut text).await.unwrap();
    assert_eq!(text, "hello world");
}
