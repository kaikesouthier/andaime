//! Actions send real input, and a login is never filled in.

use super::*;
use crate::browse::drive;
use crate::browse::tests::{Fake, Gatekeeper, fake, methods, plan};
use crate::cdp::Cdp;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[tokio::test(start_paused = true)]
async fn actions_click_with_the_mouse_and_never_fill_logins() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let actions = vec![
        Action::Click("#more".into()),
        Action::Type { selector: "#q".into(), text: "vps".into(), submit: true },
        Action::Scroll { to_bottom: true },
        Action::Type { selector: "#password".into(), text: "hunter2".into(), submit: false },
        Action::Click("#never".into()),
    ];
    let out = drive(fake(&log), &plan(actions), &mut gate).await.unwrap();
    let m = methods(&log);
    assert_eq!(m.iter().filter(|m| *m == "Input.dispatchMouseEvent").count(), 3);
    assert_eq!(m.iter().filter(|m| *m == "Input.insertText").count(), 1, "the password was never typed");
    assert!(out.notes.iter().any(|n| n.contains("never fills in credentials")), "{:?}", out.notes);
    let typed = log
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m["method"] == "Input.insertText")
        .map(|m| m["params"]["text"].clone())
        .collect::<Vec<_>>();
    assert_eq!(typed, [json!("vps")]);
    let missing = drive(fake(&log), &plan(vec![Action::Click("#missing".into())]), &mut gate).await.unwrap();
    assert!(missing.notes.iter().any(|n| n.contains("no element matches `#missing`")), "{:?}", missing.notes);
    // Two-step logins: a username or email field is refused even without a password field,
    // while a plain search box remains usable.
    let log = Arc::new(Mutex::new(Vec::new()));
    let out = drive(
        fake(&log),
        &plan(vec![Action::Type { selector: "#search".into(), text: "rust".into(), submit: false }]),
        &mut gate,
    )
    .await
    .unwrap();
    let typed: Vec<Value> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m["method"] == "Input.insertText")
        .map(|m| m["params"]["text"].clone())
        .collect();
    assert_eq!(typed, [json!("rust")], "the plain search field is still typed into");
    assert!(out.notes.iter().any(|n| n.contains("typed 4 characters into `#search`")), "{:?}", out.notes);
    for refused in ["#email", "#username", "#account", "#aria-user", "#form-user"] {
        let out = drive(
            fake(&log),
            &plan(vec![Action::Type { selector: refused.into(), text: "alice".into(), submit: false }]),
            &mut gate,
        )
        .await
        .unwrap();
        assert!(
            out.notes.iter().any(|n| n.contains(&format!("`{refused}` is a login or password field"))),
            "{refused}: {:?}",
            out.notes
        );
    }
    let typed: Vec<Value> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m["method"] == "Input.insertText")
        .map(|m| m["params"]["text"].clone())
        .collect();
    assert_eq!(typed, [json!("rust")], "no credential field was typed into");
}

fn ax_page() -> Value {
    json!([
        {"ignored": false, "role": {"value": "heading"}, "name": {"value": "Example"},
         "properties": [{"name": "level", "value": {"value": 1}}]},
        {"ignored": false, "role": {"value": "textbox"}, "name": {"value": "Search"},
         "value": {"value": "rust"}, "backendDOMNodeId": 21, "properties": []},
        {"ignored": false, "role": {"value": "button"}, "name": {"value": "Go"},
         "backendDOMNodeId": 22, "properties": [{"name": "disabled", "value": {"value": false}}]},
        {"ignored": true, "role": {"value": "button"}, "name": {"value": "Hidden"}, "backendDOMNodeId": 23}
    ])
}

fn fake_with_ax(log: &Arc<Mutex<Vec<Value>>>) -> Cdp<Fake> {
    Cdp::new(Fake {
        log: Arc::clone(log),
        queue: VecDeque::new(),
        html: "<p>Hello</p>".into(),
        document: Value::Null,
        ax_nodes: ax_page(),
        box_model: Some(json!([100.0, 200.0, 300.0, 200.0, 300.0, 260.0, 100.0, 260.0])),
        token: false,
        location: "https://example.org/".into(),
        iframe: false,
        wall: false,
    })
}

#[tokio::test(start_paused = true)]
async fn an_ax_snapshot_gives_refs_and_actions_click_by_ref_or_role() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let mut ax_plan =
        plan(vec![Action::Click("e3".into()), Action::ClickAx { role: "button".into(), name: "go".into() }]);
    ax_plan.ax = true;
    let out = drive(fake_with_ax(&log), &ax_plan, &mut gate).await.unwrap();
    assert_eq!(out.ax.len(), 3, "ignored nodes are left out: {:?}", out.ax);
    assert_eq!((out.ax[0].id.as_str(), out.ax[0].role.as_str(), out.ax[0].name.as_str()), ("e1", "heading", "Example"));
    assert_eq!(out.ax[0].properties, ["level=1"]);
    assert_eq!(out.ax[1].value.as_deref(), Some("rust"));
    assert_eq!(out.ax[2].backend_id, Some(22));
    assert!(!out.ax_truncated);
    assert!(out.notes.iter().any(|n| n == "clicked `e3`"), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n.contains("clicked button \"Go\"")), "{:?}", out.notes);
    let calls = log.lock().unwrap().clone();
    let pressed: Vec<&Value> = calls
        .iter()
        .filter(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
        .collect();
    assert_eq!(pressed.len(), 2, "one click each for the ref and click_ax actions");
    assert_eq!((pressed[0]["params"]["x"].as_f64(), pressed[0]["params"]["y"].as_f64()), (Some(200.0), Some(230.0)));
    let boxes: Vec<&Value> =
        calls.iter().filter(|m| m["method"] == "DOM.getBoxModel" && m["params"]["backendNodeId"] == 22).collect();
    assert!(!boxes.is_empty(), "the ref resolved through its backend node id");

    // click_ax takes a snapshot to find its element, but without `ax: true` the result does
    // not report that internal (now stale) tree.
    let log = Arc::new(Mutex::new(Vec::new()));
    let out =
        drive(fake_with_ax(&log), &plan(vec![Action::ClickAx { role: "button".into(), name: "Go".into() }]), &mut gate)
            .await
            .unwrap();
    assert!(out.ax.is_empty(), "{:?}", out.ax);
    assert!(out.notes.iter().any(|n| n.contains("clicked button \"Go\"")), "{:?}", out.notes);
    assert!(methods(&log).contains(&"Accessibility.getFullAXTree".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn hover_check_select_and_key_actions_dispatch_real_input() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let actions = vec![
        Action::Hover("#go".into()),
        Action::Check { target: "#agree".into(), checked: true },
        Action::Select { target: "#choice".into(), value: Some("b".into()), label: None },
        Action::Key("Enter".into()),
        Action::Check { target: "#missing".into(), checked: true },
    ];
    let out = drive(fake(&log), &plan(actions), &mut gate).await.unwrap();
    assert!(out.notes.iter().any(|n| n == "hovered `#go`"), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n == "checked `#agree`"), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n == "selected \"Beta\" (b) in `#choice`"), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n == "pressed Enter"), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n.contains("no element matches `#missing`")), "{:?}", out.notes);
    let calls = log.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
            .count(),
        1,
        "the check clicks once; hover only moves"
    );
    let keys: Vec<&Value> = calls.iter().filter(|m| m["method"] == "Input.dispatchKeyEvent").collect();
    assert_eq!(keys.len(), 2, "keyDown and keyUp");
    assert_eq!(keys[0]["params"]["key"], "Enter");
    assert_eq!(keys[0]["params"]["type"], "keyDown");
}

#[tokio::test(start_paused = true)]
async fn ref_targets_work_for_type_check_select_and_hover() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let cdp = Cdp::new(Fake {
        log: Arc::clone(&log),
        queue: VecDeque::new(),
        html: "<p>Hello</p>".into(),
        document: Value::Null,
        ax_nodes: json!([
            {"ignored": false, "role": {"value": "textbox"}, "name": {"value": "Search"}, "backendDOMNodeId": 21},
            {"ignored": false, "role": {"value": "checkbox"}, "name": {"value": "Agree"}, "backendDOMNodeId": 22},
            {"ignored": false, "role": {"value": "combobox"}, "name": {"value": "Choice"}, "backendDOMNodeId": 23}
        ]),
        box_model: Some(json!([0.0, 0.0, 100.0, 0.0, 100.0, 40.0, 0.0, 40.0])),
        token: false,
        location: "https://example.org/".into(),
        iframe: false,
        wall: false,
    });
    let mut step_plan = plan(vec![
        Action::Type { selector: "@e1".into(), text: "rust".into(), submit: false },
        Action::Hover("e1".into()),
        Action::Check { target: "e2".into(), checked: true },
        Action::Select { target: "e3".into(), value: Some("b".into()), label: None },
    ]);
    step_plan.ax = true;
    let out = drive(cdp, &step_plan, &mut gate).await.unwrap();
    assert!(out.notes.iter().any(|n| n.contains("typed 4 characters into `@e1`")), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n == "hovered `e1`"), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n == "checked `e2`"), "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n.contains("selected \"Beta\" (b) in `e3`")), "{:?}", out.notes);
    let calls = log.lock().unwrap().clone();
    assert!(calls.iter().any(|m| m["method"] == "Input.insertText" && m["params"]["text"] == "rust"));
    let funs: Vec<&str> = calls
        .iter()
        .filter(|m| m["method"] == "Runtime.callFunctionOn")
        .filter_map(|m| m["params"]["functionDeclaration"].as_str())
        .collect();
    assert!(funs.iter().any(|f| f.contains("const meta")), "ref type used the credential check");
    assert!(funs.iter().any(|f| f.contains("checkable")), "ref check used the checkable check");
    assert!(funs.iter().any(|f| f.contains("el.options")), "ref select used the option lookup");
    let missing = drive(fake(&log), &plan(vec![Action::Click("e99".into())]), &mut gate).await.unwrap();
    assert!(missing.notes.iter().any(|n| n.contains("snapshot has no element `e99`")), "{:?}", missing.notes);
}
