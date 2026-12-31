use super::*;
use std::sync::Arc;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

fn task(kind: Kind) -> Task {
    Task {
        kind,
        page_url: "https://a.test/signup".into(),
        site_key: "0x4AAAAAAA".into(),
        user_agent: "Mozilla/5.0 Chrome/159".into(),
        action: Some("login".into()),
        enterprise_s: None,
    }
}

#[test]
fn task_shapes_per_service() {
    let t = task_json(Service::TwoCaptcha, &task(Kind::Turnstile)).unwrap();
    assert_eq!(t["type"], "TurnstileTaskProxyless");
    assert_eq!((t["action"].as_str(), t["userAgent"].as_str()), (Some("login"), Some("Mozilla/5.0 Chrome/159")));
    let t = task_json(Service::CapMonster, &task(Kind::Turnstile)).unwrap();
    assert_eq!(
        (t["type"].as_str(), t["pageAction"].as_str(), t["userAgent"].as_str()),
        (Some("TurnstileTask"), Some("login"), Some("Mozilla/5.0 Chrome/159"))
    );
    assert!(
        t.get("proxyType").is_none() && t.get("cloudflareTaskType").is_none(),
        "never a proxy, never the check page: {t}"
    );
    let t = task_json(Service::TwoCaptcha, &task(Kind::RecaptchaV3 { enterprise: false })).unwrap();
    assert_eq!((t["minScore"].as_f64(), t["pageAction"].as_str()), (Some(0.3), Some("login")));
    let t = task_json(Service::CapMonster, &task(Kind::RecaptchaV2 { invisible: true, enterprise: false })).unwrap();
    assert_eq!((t["type"].as_str(), t["isInvisible"].as_bool()), (Some("RecaptchaV2Task"), Some(true)));
    assert!(t.get("userAgent").is_none(), "the user agent only on Turnstile tasks");
    // The Cloudflare check page goes to no service: only the free attempt.
    for service in SERVICES {
        assert_eq!(max_price(service, Kind::CloudflareChallenge), None);
        assert!(
            task_json(service, &task(Kind::CloudflareChallenge)).unwrap_err().contains("not sent to a solving service")
        );
    }
    assert!(task_json(Service::CapMonster, &task(Kind::HCaptcha)).unwrap_err().contains("free checkbox"));
    assert_eq!(max_price(Service::CapMonster, Kind::RecaptchaV2 { invisible: false, enterprise: false }), Some(0.0006));
    assert_eq!(Service::parse("CapMonster Cloud"), Some(Service::CapMonster));
    assert_eq!(Service::parse("2Captcha"), Some(Service::TwoCaptcha));
}

#[test]
fn errors_never_show_the_key() {
    let e = api_error(Service::CapMonster, &json!({"errorId": 1, "errorCode": "ERROR_ZERO_BALANCE"})).unwrap();
    assert!(e.contains("no balance"));
    assert_eq!(api_error(Service::TwoCaptcha, &json!({"errorId": 0, "taskId": 1})), None);
}

#[test]
fn days_and_spend() {
    assert_eq!(utc_day(std::time::UNIX_EPOCH), "1970-01-01");
    assert_eq!(utc_day(std::time::UNIX_EPOCH + Duration::from_secs(1_765_670_400)), "2025-12-14");
    let dir = tempfile::tempdir().unwrap();
    let s = Spend::new(dir.path().join("web").join("captcha-spend.json"));
    assert_eq!(s.today(), 0.0);
    s.add(0.0013);
    s.add(0.00299);
    assert!((s.today() - 0.00429).abs() < 1e-9);
    // Reservations: checked and counted at once; a cap that would be passed refuses.
    assert_eq!(s.reserve(0.003, 0.01), Ok(()));
    assert!((s.today() - 0.00729).abs() < 1e-9);
    assert!(s.reserve(0.003, 0.01).is_err_and(|spent| (spent - 0.00729).abs() < 1e-9));
    s.settle(0.003, 0.00145);
    assert!((s.today() - 0.00574).abs() < 1e-9, "the solve's own cost replaces the reservation");
    s.settle(0.0, 0.0);
    assert!(
        std::fs::read_dir(dir.path().join("web")).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")),
        "no temporary file is left"
    );
    // Many at once: never past the cap.
    let cap = s.today() + 0.01;
    let path = dir.path().join("web").join("captcha-spend.json");
    let ok = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..8).map(|_| sc.spawn(|| Spend::new(path.clone()).reserve(0.003, cap).is_ok())).collect();
        hs.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count()
    });
    assert_eq!(ok, 3, "0.01 holds three reservations of 0.003");
    assert!(s.today() <= cap + 1e-9);
    assert_eq!(page_address("https://a.test/cb/x?code=1&token=2#frag"), "https://a.test/cb/x");
    assert_eq!(page_address("https://u:p@a.test:8443/"), "https://a.test:8443/");
}

#[test]
fn keys_and_service_choice() {
    let none = Solver::default();
    assert_eq!(none.service(), None);
    assert_eq!(none.daily_cap_usd(), 0.0);
    let one = Solver::default().with_key(Service::TwoCaptcha, "abc").with_daily_cap(1.0);
    assert_eq!(one.key(Service::TwoCaptcha), Some("abc"));
    assert_eq!(one.service(), Some(Service::TwoCaptcha));
    assert_eq!(one.daily_cap_usd(), 1.0);
    // Both keys with no choice made: ambiguous, nothing is sent.
    let both = Solver::default().with_key(Service::TwoCaptcha, "a").with_key(Service::CapMonster, "b");
    assert_eq!(both.service(), None);
    assert_eq!(both.clone().with_service(Service::CapMonster).service(), Some(Service::CapMonster));
    // A chosen service with no key is not used.
    assert_eq!(Solver::default().with_service(Service::CapMonster).key(Service::CapMonster), None);
    assert_eq!(Solver::default().with_service(Service::CapMonster).service(), None);
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> (String, Value) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = socket.read(&mut chunk).await.unwrap();
        if n == 0 {
            break buf.len();
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
        })
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = socket.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = serde_json::from_slice(&buf[head_end..head_end + len]).unwrap_or(Value::Null);
    (head, body)
}

/// A local stand-in for a solving service: answers each POST with the next reply.
async fn fake_service(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    tokio::spawn(async move {
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let (head, body) = read_request(&mut socket).await;
            seen2.lock().unwrap().push((head, body));
            let out = reply.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn a_local_service_is_polled_until_the_token_is_ready_and_the_key_stays_out_of_the_url() {
    let (base, seen) = fake_service(vec![
        json!({"errorId": 0, "taskId": 42}),
        json!({"errorId": 0, "status": "processing"}),
        json!({"errorId": 0, "status": "ready", "solution": {"gRecaptchaResponse": "token-123"}, "cost": 0.00299}),
    ])
    .await;
    let solver = Solver::default()
        .with_key(Service::TwoCaptcha, "secret-key")
        .with_service(Service::TwoCaptcha)
        .with_endpoint(Service::TwoCaptcha, base.as_str(), Duration::from_millis(5));
    let page_task = task(Kind::RecaptchaV2 { invisible: false, enterprise: false });
    let solved = solve(&solver, Service::TwoCaptcha, &page_task).await.unwrap();
    assert_eq!(solved.token, "token-123");
    assert!(solved.reported && (solved.cost_usd - 0.00299).abs() < 1e-9);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|(head, _)| !head.contains("secret-key")), "the key never goes in a URL");
        assert_eq!(seen[0].1["clientKey"], "secret-key");
        assert_eq!(seen[0].1["task"]["type"], "RecaptchaV2TaskProxyless");
        assert_eq!(seen[1].1["taskId"], 42);
        assert_eq!(seen[2].1["taskId"], 42);
    }
    // Without a reported cost the list price is recorded.
    let (base, _) = fake_service(vec![
        json!({"errorId": 0, "taskId": 7}),
        json!({"errorId": 0, "status": "ready", "solution": {"token": "tok"}}),
    ])
    .await;
    let solver = Solver::default().with_key(Service::CapMonster, "k").with_endpoint(
        Service::CapMonster,
        base.as_str(),
        Duration::from_millis(5),
    );
    let solved = solve(&solver, Service::CapMonster, &task(Kind::Turnstile)).await.unwrap();
    assert_eq!(solved.token, "tok");
    assert!(!solved.reported && (solved.cost_usd - 0.0013).abs() < 1e-9);
}

#[tokio::test]
async fn a_service_error_is_reported_without_the_key() {
    let (base, _) = fake_service(vec![json!({"errorId": 1, "errorCode": "ERROR_ZERO_BALANCE"})]).await;
    let solver = Solver::default().with_key(Service::CapMonster, "secret-key").with_endpoint(
        Service::CapMonster,
        base.as_str(),
        Duration::from_millis(5),
    );
    let err = solve(&solver, Service::CapMonster, &task(Kind::Turnstile)).await.unwrap_err();
    assert!(err.message.contains("no balance"), "{}", err.message);
    assert!(!err.message.contains("secret-key"));
    assert!(!err.created, "the service refused the task, so none was made");
    // An unsupported task sends nothing at all.
    let err = solve(&solver, Service::CapMonster, &task(Kind::HCaptcha)).await.unwrap_err();
    assert!(err.message.contains("free checkbox") && !err.created);
}

#[tokio::test]
async fn a_redirect_is_not_followed_so_the_key_is_not_replayed() {
    // A solving service that answers the createTask POST (with the key in its body) by pointing
    // at another server: the redirect must fail rather than replay the body there.
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink_url = format!("http://{}/createTask", sink.local_addr().unwrap());
    let redirect = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_url = format!("http://{}", redirect.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&hits);
    tokio::spawn(async move {
        let Ok((mut socket, _)) = redirect.accept().await else { return };
        let (_head, body) = read_request(&mut socket).await;
        seen.lock().unwrap().push(body);
        // A valid-looking answer keeps the redirect itself the only reason it fails.
        let out = r#"{"errorId":0,"taskId":1}"#;
        let response = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {sink_url}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
            out.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
    });
    let solver = Solver::default()
        .with_key(Service::TwoCaptcha, "secret-key")
        .with_service(Service::TwoCaptcha)
        .with_endpoint(Service::TwoCaptcha, redirect_url, Duration::from_millis(5));
    let err = solve(&solver, Service::TwoCaptcha, &task(Kind::Turnstile)).await.unwrap_err();
    assert!(err.created, "a request went out, so it may have made a task at the service");
    assert!(err.message.contains("307") && err.message.contains("not followed"), "{}", err.message);
    assert!(!err.message.contains("secret-key"), "{}", err.message);
    {
        let hits = hits.lock().unwrap();
        assert_eq!(hits.len(), 1, "only the addressed service saw the POST");
        assert_eq!(hits[0]["clientKey"], "secret-key");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(200), sink.accept()).await.is_err(),
        "the redirect target never received the POST, so the key was not replayed"
    );
}

#[test]
fn debug_redacts_the_api_keys() {
    let solver =
        Solver::default().with_key(Service::TwoCaptcha, "two-secret").with_key(Service::CapMonster, "cap-secret");
    let shown = format!("{solver:?}");
    assert!(shown.contains("<redacted>"), "{shown}");
    assert!(!shown.contains("two-secret") && !shown.contains("cap-secret"), "{shown}");
    let plain = format!("{:?}", Solver::default());
    assert!(!plain.contains("<redacted>"), "{plain}");
}
