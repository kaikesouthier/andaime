//! What the page complains about is kept, up to a limit.

use super::*;
use crate::browse::tests::{Gatekeeper, fake};
use std::sync::{Arc, Mutex};

#[tokio::test(start_paused = true)]
async fn a_logged_error_names_its_line_as_an_editor_counts_it() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let mut d = Driver::new(fake(&log), &mut gate);
    let entry = json!({"level": "error", "text": "Refused to run it", "url": "http://127.0.0.1/", "lineNumber": 8});
    d.on_event("Log.entryAdded", &json!({"entry": entry}), None).await.unwrap();
    assert_eq!(d.out.console_errors, ["Refused to run it (http://127.0.0.1/:9)"]);
}

#[tokio::test(start_paused = true)]
async fn console_errors_and_failed_requests_are_collected() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let mut d = Driver::new(fake(&log), &mut gate);
    d.session = "S".into();
    d.on_event(
        "Runtime.exceptionThrown",
        &json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "TypeError: x is not a function\n  at app.js"}, "url": "https://example.org/app.js", "lineNumber": 2}}),
        Some("S"),
    )
    .await
    .unwrap();
    d.on_event(
        "Runtime.consoleAPICalled",
        &json!({"type": "error", "args": [{"value": "bad"}, {"value": 3}]}),
        Some("S"),
    )
    .await
    .unwrap();
    d.on_event(
        "Log.entryAdded",
        &json!({"entry": {"level": "error", "text": "Failed to load resource", "url": "https://example.org/x"}}),
        None,
    )
    .await
    .unwrap();
    d.on_event(
        "Network.requestWillBeSent",
        &json!({"requestId": "r1", "request": {"url": "https://example.org/missing", "method": "GET"}}),
        Some("S"),
    )
    .await
    .unwrap();
    d.on_event(
        "Network.loadingFailed",
        &json!({"requestId": "r1", "errorText": "net::ERR_NAME_NOT_RESOLVED"}),
        Some("S"),
    )
    .await
    .unwrap();
    d.on_event(
        "Network.responseReceived",
        &json!({"response": {"url": "https://example.org/gone", "status": 404}}),
        Some("S"),
    )
    .await
    .unwrap();
    d.on_event("Network.loadingFailed", &json!({"requestId": "r2", "errorText": "net::ERR_ABORTED"}), Some("S"))
        .await
        .unwrap();
    assert_eq!(d.out.console_errors.len(), 3, "{:?}", d.out.console_errors);
    assert!(
        d.out.console_errors[0].contains("TypeError: x is not a function")
            && d.out.console_errors[0].contains("app.js:3"),
        "{:?}",
        d.out.console_errors
    );
    assert!(d.out.console_errors[1].contains("console.error: bad 3"), "{:?}", d.out.console_errors);
    assert!(d.out.console_errors[2].contains("Failed to load resource"), "{:?}", d.out.console_errors);
    assert_eq!(d.out.console_error_count, 3);
    assert_eq!(d.out.failed_requests.len(), 2, "{:?}", d.out.failed_requests);
    assert!(
        d.out.failed_requests[0].contains("GET https://example.org/missing")
            && d.out.failed_requests[0].contains("ERR_NAME_NOT_RESOLVED"),
        "{:?}",
        d.out.failed_requests
    );
    assert!(d.out.failed_requests[1].contains("HTTP 404 https://example.org/gone"), "{:?}", d.out.failed_requests);
    assert_eq!(d.out.failed_request_count, 2);
}
