//! What is no message is refused.

use super::*;

#[test]
fn client_messages_are_parsed_and_bounded() {
    assert_eq!(
        parse_client(r#"{"type":"subscribe","id":"win-1","what":"agent","agent":"builder-01"}"#),
        Some(ClientMsg::Subscribe {
            project: None,
            id: "win-1".into(),
            what: "agent".into(),
            target: Some("builder-01".into())
        })
    );
    assert_eq!(
        parse_client(r#"{"type":"subscribe","id":"win-2","what":"worker","worker":"w-01"}"#),
        Some(ClientMsg::Subscribe {
            project: None,
            id: "win-2".into(),
            what: "worker".into(),
            target: Some("w-01".into())
        })
    );
    assert_eq!(
        parse_client(r#"{"type":"subscribe","id":"bad","what":"task","agent":"T-001"}"#),
        Some(ClientMsg::Subscribe { project: None, id: "bad".into(), what: "task".into(), target: None })
    );
    assert_eq!(
        parse_client(r#"{"type":"unsubscribe","id":"win-1"}"#),
        Some(ClientMsg::Unsubscribe { project: None, id: "win-1".into() })
    );
    assert_eq!(
        parse_client(r#"{"type":"request","id":"r1","op":"tasks","args":{"offset":2,"limit":5}}"#),
        Some(ClientMsg::Request {
            project: None,
            id: "r1".into(),
            op: "tasks".into(),
            args: json!({"offset": 2, "limit": 5})
        })
    );
    assert_eq!(
        parse_client(r#"{"type":"request","id":"r2","op":"status"}"#),
        Some(ClientMsg::Request { project: None, id: "r2".into(), op: "status".into(), args: json!({}) })
    );
    assert_eq!(parse_client("not json"), None);
    assert_eq!(
        parse_client(r#"{"type":"watch","page":"agents","detail":null}"#),
        Some(ClientMsg::Watch { project: None, page: "agents".into(), detail: None })
    );
    assert_eq!(
        parse_client(r#"{"type":"watch","page":"fleet","detail":"w-01"}"#),
        Some(ClientMsg::Watch { project: None, page: "fleet".into(), detail: Some("w-01".into()) })
    );
    assert_eq!(
        parse_client(r#"{"type":"watch"}"#),
        Some(ClientMsg::Watch { project: None, page: String::new(), detail: None })
    );
    assert_eq!(parse_client(r#"{"type":"visible","on":false}"#), Some(ClientMsg::Visible { on: false }));
    assert_eq!(parse_client(r#"{"type":"visible"}"#), None);
    assert_eq!(parse_client(r#"{"type":"ping"}"#), Some(ClientMsg::Ping));
    assert_eq!(parse_client(r#"{"type":"other"}"#), None);
    let long =
        format!(r#"{{"type":"request","id":"x","op":"notes","args":{{"q":"{}"}}}}"#, "x".repeat(MAX_CLIENT_MESSAGE));
    assert_eq!(parse_client(&long), None);
}
