use super::*;
use reqwest::header::HeaderValue;

fn status(status: u16) -> ProviderError {
    ProviderError::Status { status, message: "m".into(), retry_after: None }
}

#[test]
fn retryable_statuses() {
    for s in [408, 429, 500, 502, 503, 504, 520, 524, 529] {
        assert!(status(s).is_retryable(), "{s}");
    }
    for s in [400, 401, 402, 403, 404, 409, 413, 422, 501, 505] {
        assert!(!status(s).is_retryable(), "{s}");
    }
}

#[test]
fn retryable_variants() {
    assert!(ProviderError::Transport("reset".into()).is_retryable());
    assert!(ProviderError::ConnectTimeout(Duration::from_secs(1)).is_retryable());
    assert!(ProviderError::Incomplete.is_retryable());
    assert!(ProviderError::EmptyReply.is_retryable());
    assert!(ProviderError::Api { status: Some(503), message: "m".into() }.is_retryable());
    assert!(!ProviderError::Api { status: None, message: "m".into() }.is_retryable());
    assert!(!ProviderError::Api { status: Some(400), message: "m".into() }.is_retryable());
    for e in [
        ProviderError::IdleTimeout(Duration::from_secs(1)),
        ProviderError::Decode("x".into()),
        ProviderError::Encode("x".into()),
        ProviderError::Cancelled,
        ProviderError::Config("x".into()),
        ProviderError::Unavailable("the budget is spent".into()),
    ] {
        assert!(!e.is_retryable(), "{e}");
    }
}

#[test]
fn the_servers_own_failures_are_worth_another_route() {
    for e in [
        ProviderError::IdleTimeout(Duration::from_secs(120)),
        ProviderError::from_stream_error(&serde_json::json!({"message": "Please retry"}), String::new),
        ProviderError::Decode("x".into()),
        ProviderError::Transport("reset".into()),
        ProviderError::Unavailable("the budget is spent".into()),
        status(401),
        status(503),
    ] {
        assert!(e.may_fail_over(), "{e}");
    }
    for e in [
        status(400),
        status(422),
        ProviderError::Api { status: Some(400), message: "m".into() },
        ProviderError::Encode("x".into()),
        ProviderError::Cancelled,
        ProviderError::Capability("no images".into()),
    ] {
        assert!(!e.may_fail_over(), "{e}: the request is at fault, or nobody wants it any more");
    }
}

#[test]
fn only_requests_that_never_ran_are_never_billed() {
    let api = |status| ProviderError::Api { status, message: "m".into() };
    for e in [
        status(429),
        status(502),
        ProviderError::ModelLimited { status: Some(429), message: "m".into(), retry_after: Duration::ZERO },
        ProviderError::Connect("refused".into()),
        ProviderError::ConnectTimeout(Duration::from_secs(1)),
        ProviderError::Encode("x".into()),
        ProviderError::Config("x".into()),
        ProviderError::Unavailable("the budget is spent".into()),
        api(Some(400)),
        api(Some(429)),
    ] {
        assert!(e.never_billed(), "{e}");
    }
    for e in [
        ProviderError::Transport("reset".into()),
        ProviderError::IdleTimeout(Duration::from_secs(1)),
        ProviderError::Decode("x".into()),
        ProviderError::Incomplete,
        ProviderError::EmptyReply,
        ProviderError::Cancelled,
        api(Some(500)),
        api(None),
    ] {
        assert!(!e.never_billed(), "{e} may have run on the server");
    }
    assert!(ProviderError::Connect("refused".into()).is_retryable());
}

#[test]
fn rate_limits_are_429_and_529_wherever_they_come_from() {
    assert!(status(429).is_rate_limited() && status(529).is_rate_limited());
    assert!(!status(503).is_rate_limited());
    assert!(ProviderError::Api { status: Some(429), message: "m".into() }.is_rate_limited());
    assert!(!ProviderError::Transport("x".into()).is_rate_limited());
    let e = ProviderError::Status { status: 429, message: "m".into(), retry_after: Some(Duration::from_secs(3)) };
    assert_eq!(e.retry_after(), Some(Duration::from_secs(3)));
    assert_eq!(e.status(), Some(429));
    assert_eq!(ProviderError::Cancelled.retry_after(), None);
    assert_eq!(ProviderError::Cancelled.status(), None);
}

#[test]
fn a_concurrency_limit_is_told_apart_from_a_start_rate_limit() {
    let concurrency = ProviderError::Status {
        status: 429,
        message: "Too many concurrent requests for this account (concurrency_limit_exceeded)".into(),
        retry_after: Some(Duration::from_secs(1)),
    };
    assert!(concurrency.is_rate_limited() && concurrency.is_concurrency_limited());
    let code = ProviderError::Status {
        status: 429,
        message: "Temporarily limited to 1 request at a time".into(),
        retry_after: None,
    };
    assert!(code.is_concurrency_limited());
    let rate = ProviderError::Status {
        status: 429,
        message: "Rate limit reached for requests (rate_limit_exceeded)".into(),
        retry_after: Some(Duration::from_secs(2)),
    };
    assert!(rate.is_rate_limited() && !rate.is_concurrency_limited());
    assert!(!status(503).is_concurrency_limited());
    let model = ProviderError::ModelLimited {
        status: Some(429),
        message: "shared usage limit".into(),
        retry_after: Duration::from_secs(20),
    };
    assert!(!model.is_concurrency_limited(), "a model limit is not a concurrency limit");
}

#[test]
fn a_concurrency_limit_states_its_cap_when_the_provider_names_one() {
    let status = |message: &str| ProviderError::Status { status: 429, message: message.into(), retry_after: None };
    let gateway = status(
        "Temporarily limited to 1 request at a time (Chat and API) due to high 24-hour usage (account_concurrency)",
    );
    assert!(gateway.is_concurrency_limited());
    assert_eq!(gateway.concurrency_limit(), Some(1));
    let two = status("Too many concurrent requests for this account: max 2 concurrent requests");
    assert!(two.is_concurrency_limited());
    assert_eq!(two.concurrency_limit(), Some(2));
    assert_eq!(status("concurrency limit is 3 (concurrency_limit_exceeded)").concurrency_limit(), Some(3));
    assert_eq!(status("concurrency_limit_exceeded").concurrency_limit(), None, "no number is stated");
    assert_eq!(status("rate_limit_exceeded: slow down").concurrency_limit(), None);
    assert_eq!(status("Temporarily limited to 1 request at a time").concurrency_limit(), Some(1));
    // Seen live: it ends in the code of a rate limit.
    let running = status(
        "This account already has 15 requests running, the most it can have at once. A request you cancelled \
             counts until its answer stops being generated. Retry when one finishes. (rate_limit_exceeded)",
    );
    assert!(running.is_concurrency_limited());
    assert_eq!(running.concurrency_limit(), Some(15));
    assert_eq!(status("Your key made 60 requests in 1 minute").concurrency_limit(), None);
    let api = ProviderError::Api { status: Some(429), message: "2 requests at a time".into() };
    assert_eq!(api.concurrency_limit(), Some(2));
    let server = status("HTTP 503 overloaded");
    assert_eq!(server.concurrency_limit(), None);
    let model = ProviderError::ModelLimited {
        status: Some(429),
        message: "1 request at a time".into(),
        retry_after: Duration::from_secs(20),
    };
    assert_eq!(model.concurrency_limit(), None, "a model limit is not an account concurrency cap");
}

#[test]
fn a_model_scoped_limit_is_its_own_kind_with_the_wait_it_names() {
    let body = br#"{"error":{"message":"This model's shared usage limit is temporarily reached","code":"provider_usage_limit_exceeded"}}"#;
    let e = ProviderError::from_response(429, body, None);
    assert!(matches!(e, ProviderError::ModelLimited { status: Some(429), .. }), "{e:?}");
    assert!(e.is_model_limited() && e.is_retryable());
    assert!(!e.is_rate_limited(), "a model's limit must not cut the account's rate");
    assert_eq!(e.retry_after(), Some(MODEL_LIMIT_WAIT), "no Retry-After: the usual wait");
    assert_eq!(e.status(), Some(429));
    for secs in [5, 45] {
        let e = ProviderError::from_response(429, body, Some(Duration::from_secs(secs)));
        assert_eq!(e.retry_after(), Some(Duration::from_secs(secs)), "the server knows how long it takes");
    }
    assert!(e.to_string().contains("shared usage limit"));

    let account = br#"{"error":{"message":"Rate limit exceeded","code":"rate_limit_exceeded"}}"#;
    let e = ProviderError::from_response(429, account, Some(Duration::from_secs(1)));
    assert!(e.is_rate_limited() && !e.is_model_limited());
    assert_eq!(e.retry_after(), Some(Duration::from_secs(1)));

    // A provider's model/daily-quota 429 (as gateways to several models send it) is a
    // model limit, so the account rate is untouched and the route fails over.
    for body in [
        br#"{"error":{"message":"Daily usage limit reached for deepseek-v4.1-flash","type":"model_limit_exceeded"}}"#
            .as_slice(),
        br#"{"detail":"You have used up today's DeepSeek budget for this key"}"#.as_slice(),
        br#"{"error":{"message":"DeepSeek daily quota exceeded","code":"daily_limit_exceeded"}}"#.as_slice(),
    ] {
        let e = ProviderError::from_response(429, body, None);
        assert!(matches!(e, ProviderError::ModelLimited { status: Some(429), .. }), "{e:?}");
        assert!(e.is_model_limited() && !e.is_rate_limited());
    }
    let concurrency = br#"{"error":{"message":"Temporarily limited to 1 request at a time (Chat and API) due to high 24-hour usage. Your limit recovers as usage drops. Retry when a request finishes. (account_concurrency)"}}"#;
    let e = ProviderError::from_response(429, concurrency, None);
    assert!(!e.is_model_limited() && e.is_rate_limited(), "{e:?}");
    let other = br#"{"error":{"message":"Daily usage limit reached for deepseek-v4.1-flash"}}"#;
    let e = ProviderError::from_response(503, other, None);
    assert!(!e.is_model_limited(), "only a 429 is a model quota limit");
}

#[test]
fn errors_inside_a_stream_are_api_errors_or_model_limits() {
    let e = ProviderError::from_stream_error(&serde_json::json!({"message": "slow down", "code": 429}), String::new);
    assert_eq!(e, ProviderError::Api { status: Some(429), message: "slow down".into() });
    // Seen live, in a stream that had begun half a minute before.
    let late = serde_json::json!({"error": {
        "message": "Request rate limit exceeded for this API key. Slow down and retry shortly.",
        "code": "provider_rate_limit_exceeded",
    }});
    let e = ProviderError::from_stream_error(&late, String::new);
    assert!(e.is_rate_limited() && e.is_retryable() && e.never_billed() && !e.is_model_limited(), "{e:?}");
    assert!(e.is_rate_limited());
    let e = ProviderError::from_stream_error(&serde_json::json!({"code": "provider_usage_limit_exceeded"}), || {
        "raw".into()
    });
    assert_eq!(e, ProviderError::ModelLimited { status: None, message: "raw".into(), retry_after: MODEL_LIMIT_WAIT });
    let scrubbed = ProviderError::ModelLimited {
        status: None,
        message: "k sk-live-0123456789".into(),
        retry_after: MODEL_LIMIT_WAIT,
    }
    .scrubbed(Some("sk-live-0123456789"));
    assert_eq!(scrubbed.to_string(), "the model is over its shared usage limit for now: k <redacted>");
}

#[test]
fn a_proxy_error_page_is_reduced_to_its_title() {
    let page =
        b"<!DOCTYPE html>\n<html><head><TITLE>example.com | 502:\n  Bad gateway</TITLE></head><body>...</body></html>";
    assert_eq!(ProviderError::from_response(502, page, None).to_string(), "HTTP 502: example.com | 502: Bad gateway");
    let untitled = b"<html><body>Bad gateway</body></html>";
    assert_eq!(ProviderError::from_response(502, untitled, None).to_string(), "HTTP 502: Bad Gateway");
    assert_eq!(html_title("<title>  </title>"), None);
    assert_eq!(html_title("<title>never closed"), None);
    assert_eq!(html_title("<titl"), None);
}

#[test]
fn response_bodies_become_messages() {
    let body = br#"{"error":{"message":"Invalid max_tokens","type":"invalid_request_error","code":"bad_max"}}"#;
    let e = ProviderError::from_response(400, body, None);
    assert_eq!(e.to_string(), "HTTP 400: Invalid max_tokens (bad_max)");
    let e = ProviderError::from_response(401, b"  Authentication Fails  ", None);
    assert_eq!(e.to_string(), "HTTP 401: Authentication Fails");
    let e = ProviderError::from_response(404, b"", None);
    assert_eq!(e.to_string(), "HTTP 404: Not Found");
    let e = ProviderError::from_response(599, b"", None);
    assert_eq!(e.to_string(), "HTTP 599: request failed");
    let e = ProviderError::from_response(503, br#"{"error":"overloaded"}"#, Some(Duration::from_secs(2)));
    assert_eq!(
        e,
        ProviderError::Status { status: 503, message: "overloaded".into(), retry_after: Some(Duration::from_secs(2)) }
    );
}

#[test]
fn scrubbing_masks_escapes_and_cuts_server_text_only() {
    let key = "sk-live-0123456789";
    let e = ProviderError::from_response(401, format!("bad key {key}\u{1b}[2J").as_bytes(), None).scrubbed(Some(key));
    assert_eq!(e.to_string(), "HTTP 401: bad key <redacted>\\x1b[2J");
    let long = ProviderError::Decode("x".repeat(10_000)).scrubbed(None);
    assert_eq!(long.to_string().chars().count(), "could not decode the response: ".len() + MAX_MESSAGE_CHARS + 1);
    let api = ProviderError::Api { status: None, message: format!("echo {key}") }.scrubbed(Some(key));
    assert_eq!(api, ProviderError::Api { status: None, message: "echo <redacted>".into() });
    assert_eq!(ProviderError::Cancelled.scrubbed(Some(key)), ProviderError::Cancelled);
}

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.insert(*k, HeaderValue::from_str(v).unwrap());
    }
    h
}

/// Sun, 06 Nov 1994 08:49:37 GMT
const NOW: Duration = Duration::from_secs(784_111_777);

fn retry_after(pairs: &[(&'static str, &str)]) -> Option<Duration> {
    parse_retry_after(&headers(pairs), UNIX_EPOCH + NOW)
}

#[test]
fn retry_after_seconds_milliseconds_and_dates() {
    assert_eq!(retry_after(&[("retry-after", "7")]), Some(Duration::from_secs(7)));
    assert_eq!(retry_after(&[("retry-after", " 1.5 ")]), Some(Duration::from_millis(1500)));
    assert_eq!(retry_after(&[("retry-after", "3"), ("retry-after-ms", "250")]), Some(Duration::from_millis(250)));
    assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 1994 08:49:47 GMT")]), Some(Duration::from_secs(10)));
    assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 1994 08:49:00 GMT")]), Some(Duration::ZERO));
    assert_eq!(retry_after(&[("retry-after", "Mon, 07 Nov 1994 08:49:37 GMT")]), Some(Duration::from_secs(86_400)));
    assert_eq!(retry_after(&[]), None);
}

#[test]
fn unreadable_retry_after_values_are_ignored() {
    for v in ["-1", "garbage", "inf", "NaN", "Sun, 06 Nov 94 08:49:37 GMT", "Sun, 32 Nov 1994 08:49:37 GMT"] {
        assert_eq!(retry_after(&[("retry-after", v)]), None, "{v}");
    }
    // A broken retry-after-ms falls back to Retry-After.
    assert_eq!(retry_after(&[("retry-after-ms", "soon"), ("retry-after", "2")]), Some(Duration::from_secs(2)));
    assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 1960 08:49:37 GMT")]), None, "before the epoch");
}

#[test]
fn absurd_retry_after_values_saturate_instead_of_panicking() {
    for v in ["99999999999999999999", "1e300", "1.7976931348623157e308"] {
        assert_eq!(retry_after(&[("retry-after", v)]), Some(MAX_RETRY_AFTER), "{v}");
    }
    assert_eq!(retry_after(&[("retry-after-ms", "1e30")]), Some(MAX_RETRY_AFTER));
    assert_eq!(retry_after(&[("retry-after", "Fri, 31 Dec 9999 23:59:59 GMT")]), Some(MAX_RETRY_AFTER));
    assert_eq!(retry_after(&[("retry-after", "Sun, 06 Nov 99999999999 08:49:37 GMT")]), None);
}

#[test]
fn civil_days() {
    assert_eq!(days_from_civil(1970, 1, 1), Some(0));
    assert_eq!(days_from_civil(1969, 12, 31), None);
    assert_eq!(days_from_civil(2000, 3, 1), Some(11_017));
    assert_eq!(days_from_civil(2026, 12, 18), Some(20_805));
}
