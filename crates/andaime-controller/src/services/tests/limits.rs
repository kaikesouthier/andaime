//! How long, how often and how many at once a service is asked, and what it may answer.

use super::*;

#[tokio::test]
async fn an_upload_takes_as_long_as_it_moves() {
    let mut w = world("max_body_kb = 65536").await;
    let token = w.call("builder-01.1.1.0").await;
    let post = || Request::builder().method("POST");
    // A second and a half in pieces, with 700 ms for an answer.
    let slow = futures::stream::unfold(0, |n| async move {
        tokio::time::sleep(ms(250)).await;
        (n < 6).then(|| (Ok::<_, std::io::Error>(Bytes::from("ab")), n + 1))
    });
    let request = post().header("Content-Length", "12");
    let answer = w.send(&w.worker, &token, "api/api/vms/1", request, Body::from_stream(slow)).await;
    assert_eq!((answer.status, &answer.json()["body"]), (201, &json!("abababababab")), "{}", answer.body);
    assert_eq!(answer.json()["headers"]["content-length"], "12");
    // One that stops in the middle is given up.
    let stuck = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from("ab"))]).chain(futures::stream::pending());
    let request = post().header("Content-Length", "12");
    let answer = w.send(&w.worker, &token, "api/api/vms/1", request, Body::from_stream(stuck)).await;
    assert_eq!(answer.refusal(), (504, "service_timed_out".into()));
    // Without its length it is held in memory, so it cannot be as long as the service would take.
    let answer = w.send(&w.worker, &token, "api/api/vms/1", post(), Body::from(vec![b'a'; (16 << 20) + 1])).await;
    assert_eq!(answer.refusal(), (411, "length_required".into()));
    assert!(answer.body.contains("Content-Length"), "{}", answer.body);
}

#[tokio::test]
async fn all_users_together_keep_to_the_rate() {
    let mut w = world("per_minute = 2").await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    assert_eq!(w.get(&one, "api/api/x").await.status, 201);
    assert_eq!(w.get(&two, "api/nothing").await.refusal().1, "not_allowed", "which does not count");
    assert_eq!(w.get(&two, "api/api/x").await.status, 201);
    let third = w.get(&one, "api/api/x").await;
    assert_eq!(third.refusal(), (429, "too_many".into()));
    let wait: u64 = third.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((50..=61).contains(&wait), "{wait}");
    assert_eq!(w.asked(), 2);
}

/// A paid data service of which only one question may be asked.
#[tokio::test]
async fn a_service_with_one_question_answers_no_other() {
    let seen = Seen::default();
    let addr = serve(&seen).await;
    let mut w = world_at(&format!("http://{addr}"), "per_day = 2\n", seen).await;
    let mut config = w.config.clone();
    config.services.get_mut("api").unwrap().allow = vec!["GET /api/v1/count".into()];
    w.config = config.validated().unwrap();
    w.restart().await;
    let token = w.call("builder-01.1.1.0").await;
    let count = w.get(&token, "api/api/v1/count?q=a%20b&exclude=c").await;
    assert_eq!(count.status, 201);
    assert!(count.headers.get("x-you-sent").is_none(), "a header nobody asked for stays behind: {:?}", count.headers);
    assert_eq!(w.seen.lock().unwrap()[0].1, "/api/v1/count?q=a%20b&exclude=c");
    for (method, path, code) in [
        ("GET", "api/v1/search?q=a", "not_allowed"),
        ("GET", "api/v1/host/192.0.2.1", "not_allowed"),
        ("GET", "api/v1/count/", "not_allowed"),
        ("GET", "api/v1/count/x", "not_allowed"),
        ("GET", "API/V1/COUNT", "not_allowed"),
        ("GET", "api/v1/Count", "not_allowed"),
        ("GET", "api/v1/count%3Fq=a", "not_allowed"),
        ("POST", "api/v1/count", "not_allowed"),
        ("HEAD", "api/v1/count", "not_allowed"),
        ("get", "api/v1/count", "not_allowed"),
        ("GET", "api/v1/count/../search", "bad_path"),
        ("GET", "api/v1/%2e%2e/v1/search", "bad_path"),
        ("GET", "api/v1/count%2f..%2fsearch", "bad_path"),
        ("GET", "api/v1/count%2F", "bad_path"),
        ("GET", "api/v1%2Fcount", "not_allowed"),
        ("GET", "api%2Fv1%2Fcount", "not_allowed"),
        ("GET", "api/v1/count%2Fsearch", "not_allowed"),
        ("GET", "api//v1/count", "bad_path"),
        ("GET", "/api/v1/count", "bad_path"),
    ] {
        assert_eq!(w.ask(method, &token, &format!("api/{path}")).await.refusal().1, code, "{method} {path}");
    }
    assert_eq!(w.asked(), 1);

    // The day's requests are counted across a restart, and what was refused is not among them.
    w.restart().await;
    assert_eq!(w.get(&token, "api/api/v1/count?q=b").await.status, 201);
    let spent = w.get(&token, "api/api/v1/count?q=c").await;
    assert_eq!(spent.refusal(), (429, "too_many_today".into()));
    assert!(spent.body.contains("2 requests a day") && spent.headers.contains_key("retry-after"), "{}", spent.body);
    let uses = w.uses();
    assert_eq!((uses.today, uses.per_day, w.asked()), (2, Some(2), 2));
}

#[tokio::test]
async fn only_so_many_are_asked_at_once() {
    let seen = Seen::default();
    let addr = serve(&seen).await;
    // The first is held for as long as the second takes to be turned away, however busy the machine is.
    let times = Times { answer: ms(60_000), idle: ms(60_000), turn: ms(1500), ..QUICK };
    let mut w = world_timed(&format!("http://{addr}/v2"), "at_once = 1", seen, times).await;
    let (one, two) = (w.call("builder-01.1.1.0").await, w.call("builder-02.1.1.0").await);
    let (held, turned_away) = tokio::join!(w.get(&one, "api/api/held"), async {
        until("the first is on its way", async || w.asked() == 1).await;
        let answer = w.get(&two, "api/api/x").await;
        w.go("answer");
        answer
    });
    assert_eq!((held.status, held.body.as_str()), (200, "held"));
    assert_eq!(turned_away.refusal(), (429, "too_many_at_once".into()));
    // An answer that is still coming counts.
    let (half, turned_away) = tokio::join!(w.get(&one, "api/api/held-half"), async {
        until("the first is on its way", async || w.asked() == 2).await;
        tokio::time::sleep(ms(50)).await;
        let answer = w.get(&two, "api/api/x").await;
        w.go("rest");
        answer
    });
    assert_eq!((half.status, half.body.as_str()), (200, "half and half"));
    assert_eq!(turned_away.refusal(), (429, "too_many_at_once".into()));
    // Those that need not wait long do not notice.
    let (a, b, c) = tokio::join!(w.get(&one, "api/api/x"), w.get(&two, "api/api/y"), w.get(&two, "api/api/z"));
    assert_eq!([a.status, b.status, c.status], [201; 3]);
    assert_eq!(w.asked(), 5);
}

#[tokio::test]
async fn a_service_that_misbehaves_costs_a_clear_answer() {
    let mut w = world("").await;
    let token = w.call("builder-01.1.1.0").await;
    let moved = w.get(&token, "api/api/moved").await;
    assert_eq!((moved.status, &moved.headers["location"]), (302, &"/v2/api/secret".parse().unwrap()));
    assert_eq!(w.asked(), 1, "it is not followed");
    assert_eq!(w.get(&token, "api/api/hang").await.refusal(), (504, "service_timed_out".into()));
    assert_eq!(w.get(&token, "api/api/packed").await.refusal(), (502, "service_failed".into()));
    let half = w.get(&token, "api/api/half").await;
    assert_eq!((half.status, half.body.as_str()), (200, "broken off"));
    let uses = w.uses();
    assert_eq!((uses.allowed, uses.failed), (2, 2));

    std::fs::remove_file(w.dir.path().join("api.header")).unwrap();
    let keyless = w.get(&token, "api/api/x").await;
    assert_eq!(keyless.refusal(), (503, "no_key".into()));
    assert!(!keyless.body.contains("api.header"), "where the key lies is not the caller's business: {}", keyless.body);
    assert_eq!(w.asked(), 4);
}
