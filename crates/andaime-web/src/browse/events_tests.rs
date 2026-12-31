//! What the page complains about is kept, up to a limit.

use super::*;
use crate::browse::Gate;
use crate::browse::tests::{Gatekeeper, fake};
use crate::cdp::{Cdp, CdpError};
use crate::urls;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use url::Url;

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

/// A gate that applies the address rules to pages and resources alike, as the web tool's does,
/// and remembers which each one was.
#[derive(Default)]
struct PolicyGate {
    pages: Vec<String>,
    resources: Vec<String>,
}

#[async_trait]
impl Gate for PolicyGate {
    async fn admit(&mut self, url: &Url) -> Result<(), String> {
        self.pages.push(url.to_string());
        urls::check_url(url, false).map_err(|e| e.to_string())
    }

    async fn admit_resource(&mut self, url: &Url) -> Result<(), String> {
        self.resources.push(url.to_string());
        urls::check_url(url, false).map_err(|e| e.to_string())
    }
}

#[tokio::test(start_paused = true)]
async fn a_subframe_or_resource_request_to_a_private_address_is_failed_not_continued() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = PolicyGate::default();
    let (pages, refused) = {
        let mut d = Driver::new(fake(&log), &mut gate);
        d.session = "S".into();
        d.frame = "F".into();
        d.attached.push("C1".into());
        // A sub-frame's document, an XHR/fetch and a script from this frame, and a document
        // request and a fetch from an attached child target (an out-of-process iframe or worker).
        let attempts = [
            ("R1", Some("S"), "F", "Fetch"),
            ("R2", Some("S"), "F", "XHR"),
            ("R3", Some("S"), "F", "Script"),
            ("R4", Some("S"), "child-frame", "Document"),
            ("R5", Some("C1"), "F", "Document"),
            ("R6", Some("C1"), "F", "Fetch"),
        ];
        for (id, session, frame, kind) in attempts {
            let params = json!({
                "requestId": id, "frameId": frame, "resourceType": kind,
                "request": {"url": "http://127.0.0.1:7300/admin"}
            });
            d.on_event("Fetch.requestPaused", &params, session).await.unwrap();
        }
        (d.pages, d.out.refused.clone())
    };
    assert!(gate.pages.is_empty(), "resources do not take the page's turn or count: {:?}", gate.pages);
    assert_eq!(gate.resources.len(), 6, "{:?}", gate.resources);
    assert_eq!(pages, 0, "no resource counts as a page");
    assert!(refused.is_none(), "a blocked resource does not refuse the whole page");
    let sent = log.lock().unwrap().clone();
    let failed: Vec<&Value> = sent.iter().filter(|m| m["method"] == "Fetch.failRequest").collect();
    assert_eq!(failed.len(), 6, "{sent:?}");
    for m in &failed {
        assert_eq!(m["params"]["errorReason"], "BlockedByClient", "{m}");
    }
    assert!(
        failed.iter().any(|m| m["sessionId"] == "C1"),
        "an attached child target is answered on its own session: {failed:?}"
    );
    assert!(!sent.iter().any(|m| m["method"] == "Fetch.continueRequest"), "{sent:?}");
}

#[tokio::test(start_paused = true)]
async fn a_main_frame_document_to_a_private_address_is_counted_and_refused() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = PolicyGate::default();
    let (pages, refused) = {
        let mut d = Driver::new(fake(&log), &mut gate);
        d.session = "S".into();
        d.frame = "F".into();
        let params = json!({
            "requestId": "R1", "frameId": "F", "resourceType": "Document",
            "request": {"url": "http://127.0.0.1:7300/admin"}
        });
        d.on_event("Fetch.requestPaused", &params, Some("S")).await.unwrap();
        (d.pages, d.out.refused.clone())
    };
    assert_eq!(gate.pages, ["http://127.0.0.1:7300/admin"]);
    assert!(gate.resources.is_empty());
    assert_eq!(pages, 1);
    let why = refused.unwrap();
    assert!(why.contains("local or private address"), "{why}");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|m| m["method"] == "Fetch.failRequest" && m["params"]["errorReason"] == "BlockedByClient"),
        "{sent:?}"
    );
    assert!(!sent.iter().any(|m| m["method"] == "Fetch.continueRequest"), "{sent:?}");
}

/// A browser that answers the child session's `Fetch.enable` with an error and says nothing else.
struct RefusesChildFetch {
    log: Arc<Mutex<Vec<Value>>>,
    answer: Option<String>,
}

#[async_trait]
impl Transport for RefusesChildFetch {
    async fn send(&mut self, message: String) -> Result<(), CdpError> {
        let m: Value = serde_json::from_str(&message).unwrap();
        self.log.lock().unwrap().push(m.clone());
        if m["method"] == "Fetch.enable" && m["sessionId"] == "C1" {
            let id = m["id"].as_u64().unwrap();
            self.answer =
                Some(json!({"id": id, "error": {"code": -32000, "message": "Fetch is not available"}}).to_string());
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<String, CdpError> {
        match self.answer.take() {
            Some(message) => Ok(message),
            None => std::future::pending().await,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_child_target_whose_fetch_enable_fails_is_not_resumed() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let cdp = Cdp::new(RefusesChildFetch { log: Arc::clone(&log), answer: None });
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let mut d = Driver::new(cdp, &mut gate);
    d.session = "S".into();
    d.frame = "F".into();
    d.ready = true;
    let params = json!({"sessionId": "C1", "targetInfo": {"type": "iframe", "targetId": "F1"}});
    let err = d.on_event("Target.attachedToTarget", &params, Some("S")).await.unwrap_err();
    match err {
        BrowseError::Command { method, message } => {
            assert_eq!(method, "Fetch.enable");
            assert!(message.contains("Fetch is not available"), "{message}");
        }
        other => panic!("not a command failure: {other:?}"),
    }
    let sent = log.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "only Fetch.enable was sent: {sent:?}");
    assert_eq!((sent[0]["method"].as_str(), sent[0]["sessionId"].as_str()), (Some("Fetch.enable"), Some("C1")));
    assert!(
        !sent.iter().any(|m| m["method"] == "Runtime.runIfWaitingForDebugger"),
        "a child whose Fetch could not be enabled is never resumed ungated: {sent:?}"
    );
}
