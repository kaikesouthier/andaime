//! A captcha is clicked once, and what became of it is reported.

use super::*;
use crate::browse::tests::{Fake, Gatekeeper, methods, plan, plan_with};
use crate::browse::{Action, CaptchaOptions, drive};
use crate::captcha_solver::Solver;
use crate::cdp::Cdp;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

fn wall_page() -> Value {
    json!({"nodeName": "#document", "backendNodeId": 1, "children": [
        {"nodeName": "HTML", "backendNodeId": 2, "children": [
            {"nodeName": "HEAD", "backendNodeId": 3, "children": [
                {"nodeName": "TITLE", "backendNodeId": 4, "children": [
                    {"nodeName": "#text", "backendNodeId": 5, "nodeValue": "Just a moment..."}
                ]}
            ]},
            {"nodeName": "BODY", "backendNodeId": 6, "children": [
                {"nodeName": "SCRIPT", "backendNodeId": 7,
                 "attributes": ["src", "/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1"]},
                {"nodeName": "IFRAME", "backendNodeId": 8,
                 "attributes": ["src", "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/g/turnstile/if/ov2/av0/rcv/abc/0x4AAAAAAABkMYinukE8nzY/light/normal"]}
            ]}
        ]}
    ]})
}

#[tokio::test(start_paused = true)]
async fn a_cloudflare_wall_is_clicked_once_in_its_own_frame_and_clears() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let cdp = Cdp::new(Fake {
        log: Arc::clone(&log),
        queue: VecDeque::new(),
        html: "<p>it works!</p>".into(),
        document: wall_page(),
        ax_nodes: json!([{"role": {"value": "checkbox"}, "name": {"value": "Verify you are human"},
            "backendDOMNodeId": 33, "properties": []}]),
        box_model: Some(json!([0.0, 0.0, 300.0, 0.0, 300.0, 65.0, 0.0, 65.0])),
        token: false,
        location: "https://example.org/".into(),
        iframe: false,
        wall: true,
    });
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let out = drive(cdp, &plan(vec![Action::Captcha(CaptchaMethod::Auto)]), &mut gate).await.unwrap();
    assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("passed"));
    let sent = log.lock().unwrap().clone();
    let pressed: Vec<&Value> = sent
        .iter()
        .filter(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
        .collect();
    assert_eq!(pressed.len(), 1, "one clean click");
    assert_eq!(pressed[0]["sessionId"], "C1", "the click goes to the challenge frame's own session");
    assert_eq!((pressed[0]["params"]["x"].as_f64(), pressed[0]["params"]["y"].as_f64()), (Some(13.0), Some(33.0)));
    let m = methods(&log);
    assert!(m.contains(&"Page.addScriptToEvaluateOnNewDocument".to_owned()));
    assert!(m.contains(&"Emulation.setFocusEmulationEnabled".to_owned()));
}

fn turnstile_page() -> Value {
    json!({"nodeName": "#document", "backendNodeId": 1, "children": [
        {"nodeName": "HTML", "backendNodeId": 2, "children": [
            {"nodeName": "HEAD", "backendNodeId": 3, "children": []},
            {"nodeName": "BODY", "backendNodeId": 6, "children": [
                {"nodeName": "DIV", "backendNodeId": 10,
                 "attributes": ["class", "cf-turnstile", "data-sitekey", "0x4AAAAAAABkMYinukE8nzY"],
                 "children": [
                     {"nodeName": "IFRAME", "backendNodeId": 11, "attributes": ["src", "https://challenges.cloudflare.com/turnstile/if/abc/0x4AAAAAAABkMYinukE8nzY/light/normal/x"], "children": []},
                     {"nodeName": "INPUT", "backendNodeId": 13, "attributes": ["type", "hidden", "name", "cf-turnstile-response"], "children": []}
                 ]}
            ]}
        ]}
    ]})
}

fn cloudflare_page() -> Value {
    json!({"nodeName": "#document", "backendNodeId": 1, "children": [
        {"nodeName": "HTML", "backendNodeId": 2, "children": [
            {"nodeName": "HEAD", "backendNodeId": 3, "children": [
                {"nodeName": "TITLE", "backendNodeId": 4, "children": [
                    {"nodeName": "#text", "backendNodeId": 5, "nodeValue": "Just a moment..."}
                ]}
            ]},
            {"nodeName": "BODY", "backendNodeId": 6, "children": [
                {"nodeName": "SCRIPT", "backendNodeId": 20, "attributes": [], "children": [
                    {"nodeName": "#text", "backendNodeId": 21, "nodeValue": "window._cf_chl_opt={cvId:'3'}"}
                ]},
                {"nodeName": "IFRAME", "backendNodeId": 23, "attributes": ["src", "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/g/turnstile/if/ov2/av0/rcv0/0/xyz/0x4AAAAAAADnPIDROrmt1Wwj/light/normal"], "children": []}
            ]}
        ]}
    ]})
}

fn checkbox_ax() -> Value {
    json!([{"ignored": false, "role": {"value": "checkbox"}, "name": {"value": "Verify you are human"},
            "backendDOMNodeId": 14, "properties": [{"name": "checked", "value": {"value": false}}]}])
}

#[tokio::test(start_paused = true)]
async fn a_captcha_checkbox_is_clicked_through_the_frame_accessibility_tree() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let fake = Fake {
        log: Arc::clone(&log),
        queue: VecDeque::new(),
        html: "<p>Sign up</p>".into(),
        document: turnstile_page(),
        ax_nodes: checkbox_ax(),
        box_model: Some(json!([100.0, 200.0, 120.0, 200.0, 120.0, 220.0, 100.0, 220.0])),
        token: false,
        location: "https://example.org/form".into(),
        iframe: true,
        wall: false,
    };
    let out = drive(Cdp::new(fake), &plan(vec![Action::Captcha(CaptchaMethod::Auto)]), &mut gate).await.unwrap();
    assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("passed"), "{:?}", out.captcha);
    assert_eq!(out.captcha.as_ref().and_then(|c| c["kind"].as_str()), Some("turnstile"));
    assert!(
        out.notes.iter().any(|n| n.contains("passed for free (after one click on its checkbox)")),
        "{:?}",
        out.notes
    );
    let calls = log.lock().unwrap().clone();
    // The DOM is read with shadow roots pierced.
    assert!(
        calls
            .iter()
            .any(|m| m["method"] == "DOM.getDocument" && m["params"]["depth"] == -1 && m["params"]["pierce"] == true)
    );
    // The widget's own frame session is read first, then clicked there with real mouse events.
    let ax = calls.iter().find(|m| m["method"] == "Accessibility.getFullAXTree").unwrap();
    assert_eq!(ax["sessionId"], "C1");
    let press = calls
        .iter()
        .find(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
        .unwrap();
    assert_eq!(press["sessionId"], "C1");
    assert_eq!((press["params"]["x"].as_f64(), press["params"]["y"].as_f64()), (Some(113.0), Some(210.0)));
    // The token was handed to the response field by the page script, never by an override.
    assert!(calls.iter().any(|m| m["method"] == "Runtime.evaluate"
        && m["params"]["expression"].as_str().is_some_and(|e| e.contains("cf-turnstile-response"))));
}

#[tokio::test(start_paused = true)]
async fn a_captcha_on_arrival_gets_the_short_free_attempt_and_is_reported() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let fake = Fake {
        log: Arc::clone(&log),
        queue: VecDeque::new(),
        html: "<p>Checking</p>".into(),
        document: cloudflare_page(),
        ax_nodes: Value::Null,
        box_model: None,
        token: false,
        location: "https://example.org/".into(),
        iframe: false,
        wall: true,
    };
    let options = CaptchaOptions { solver: Solver::default(), auto: true };
    let out = drive(Cdp::new(fake), &plan_with(vec![], options), &mut gate).await.unwrap();
    assert_eq!(out.captcha.as_ref().and_then(|c| c["kind"].as_str()), Some("cloudflare_challenge"));
    assert!(
        out.notes.iter().any(|n| n.contains("did not pass") && n.contains("use another source")),
        "{:?}",
        out.notes
    );
}

#[tokio::test(start_paused = true)]
async fn captcha_actions_report_no_captcha_and_refuse_unsupported_solves() {
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    // A page with no captcha.
    let log = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        log: Arc::clone(&log),
        queue: VecDeque::new(),
        html: "<p>Hello</p>".into(),
        document: json!({"nodeName": "#document", "backendNodeId": 1, "children": [
            {"nodeName": "HTML", "backendNodeId": 2, "children": [{"nodeName": "BODY", "backendNodeId": 3, "children": []}]}
        ]}),
        ax_nodes: Value::Null,
        box_model: None,
        token: false,
        location: "https://example.org/".into(),
        iframe: false,
        wall: false,
    };
    let out = drive(Cdp::new(fake), &plan(vec![Action::Captcha(CaptchaMethod::Auto)]), &mut gate).await.unwrap();
    assert!(out.notes.iter().any(|n| n.contains("no captcha found")), "{:?}", out.notes);
    assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("none"));

    // The Cloudflare interstitial is never sent to a service.
    let log = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        log: Arc::clone(&log),
        queue: VecDeque::new(),
        html: "<p>Checking</p>".into(),
        document: cloudflare_page(),
        ax_nodes: Value::Null,
        box_model: None,
        token: false,
        location: "https://example.org/".into(),
        iframe: false,
        wall: false,
    };
    let options = CaptchaOptions {
        solver: Solver::default().with_key(Service::TwoCaptcha, "k").with_service(Service::TwoCaptcha),
        auto: false,
    };
    let out = drive(Cdp::new(fake), &plan_with(vec![Action::Captcha(CaptchaMethod::Solve)], options), &mut gate)
        .await
        .unwrap();
    assert!(out.notes.iter().any(|n| n.contains("not sent to a solving service")), "{:?}", out.notes);
    assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("failed"));

    // A widget with no service set up: nothing is sent.
    let turnstile_fake = || Fake {
        log: Arc::new(Mutex::new(Vec::new())),
        queue: VecDeque::new(),
        html: "<p>Form</p>".into(),
        document: turnstile_page(),
        ax_nodes: Value::Null,
        box_model: None,
        token: false,
        location: "https://example.org/form".into(),
        iframe: false,
        wall: false,
    };
    let out =
        drive(Cdp::new(turnstile_fake()), &plan(vec![Action::Captcha(CaptchaMethod::Solve)]), &mut gate).await.unwrap();
    assert!(out.notes.iter().any(|n| n.contains("no captcha solving service is set up")), "{:?}", out.notes);

    // A spend file already at the daily cap: refused before any request.
    let dir = tempfile::tempdir().unwrap();
    let spend = captcha_solver::Spend::new(dir.path().join("web").join("captcha-spend.json"));
    spend.add(1.0);
    let solver = Solver::default()
        .with_key(Service::TwoCaptcha, "k")
        .with_service(Service::TwoCaptcha)
        .with_daily_cap(1.0)
        .with_spend(spend);
    let out = drive(
        Cdp::new(turnstile_fake()),
        &plan_with(vec![Action::Captcha(CaptchaMethod::Solve)], CaptchaOptions { solver, auto: false }),
        &mut gate,
    )
    .await
    .unwrap();
    assert!(out.notes.iter().any(|n| n.contains("budget is used up")), "{:?}", out.notes);

    // A cap of zero turns paid solving off.
    let dir = tempfile::tempdir().unwrap();
    let solver = Solver::default()
        .with_key(Service::TwoCaptcha, "k")
        .with_service(Service::TwoCaptcha)
        .with_daily_cap(0.0)
        .with_spend(captcha_solver::Spend::new(dir.path().join("captcha-spend.json")));
    let out = drive(
        Cdp::new(turnstile_fake()),
        &plan_with(vec![Action::Captcha(CaptchaMethod::Solve)], CaptchaOptions { solver, auto: false }),
        &mut gate,
    )
    .await
    .unwrap();
    assert!(out.notes.iter().any(|n| n.contains("turned off")), "{:?}", out.notes);
}
