use super::*;
use andaime_core::ToolCall;

fn stored(m: &ChatMessage) -> String {
    serde_json::to_string(m).unwrap()
}

fn tail(messages: Vec<(u64, String)>) -> SessionTail {
    SessionTail {
        kind: "task".into(),
        task_id: Some("T-001".into()),
        started_at: 1,
        ended: String::new(),
        checkpoint: None,
        messages: messages.into_iter().map(|(seq, m)| (seq, 10, m)).collect(),
        skipped: 0,
        asked: None,
    }
}

#[test]
fn a_long_text_keeps_its_start_and_end_and_says_what_was_cut() {
    assert_eq!(cap("short"), "short");
    let long = format!("{}{}", "a".repeat(40_000), "é".repeat(5_000));
    let c = cap(&long);
    assert!(c.len() <= FIELD_CAP + 64, "{}", c.len());
    assert!(c.starts_with("aaa") && c.ends_with("éé"));
    assert!(c.contains("[… 33 KB cut …]"), "{}", c.get(12_280..12_320).unwrap_or_default());
}

#[test]
fn each_kind_of_message_becomes_an_entry() {
    let call = ToolCall { id: "c1".into(), name: "shell".into(), arguments: r#"{"command":"cargo test"}"#.into() };
    let t = tail(vec![
        (0, "do the checkout".into()),
        (
            1,
            stored(&ChatMessage::Assistant {
                reasoning: Some("tests first".into()),
                text: Some("Running the tests.".into()),
                tool_calls: vec![call],
            }),
        ),
        (
            2,
            stored(&ChatMessage::Tool {
                call_id: "c1".into(),
                content: "ok".into(),
                pictures: vec![
                    Picture { file: Some("ab.jpg".into()), ..Picture::new("/ at 375 px", "image/jpeg", "") },
                    Picture::new("one without a file", "image/jpeg", "AAAA"),
                ],
            }),
        ),
        (3, stored(&ChatMessage::user_text("From the owner: hurry"))),
        (4, "{".into()),
    ]);
    let e = entries(&t, None, Some("charter"));
    let shape: Vec<(i64, EntryRole, &str, bool)> =
        e.iter().map(|e| (e.seq, e.role, e.title.as_str(), e.folded)).collect();
    assert_eq!(
        shape,
        [
            (-1, EntryRole::System, "System prompt", true),
            (0, EntryRole::User, "Task packet", true),
            (1, EntryRole::Assistant, "", false),
            (2, EntryRole::Tool, "", false),
            (3, EntryRole::User, "", false),
            (4, EntryRole::System, "Unreadable message", true),
        ]
    );
    assert_eq!((e[1].text.as_str(), e[2].reasoning.as_deref()), ("do the checkout", Some("tests first")));
    assert_eq!(e[2].calls[0].name, "shell");
    assert_eq!((e[3].tool.as_deref(), e[3].call_id.as_deref(), e[3].text.as_str()), (Some("shell"), Some("c1"), "ok"));
    assert_eq!(e[3].pictures, [PictureEntry { file: "ab.jpg".into(), label: "/ at 375 px".into() }]);
}

#[test]
fn a_result_names_its_tool_from_the_request_before_after() {
    let call = ToolCall { id: "c9".into(), name: "read".into(), arguments: "{}".into() };
    let mut t = tail(vec![(5, stored(&ChatMessage::tool_text("c9", "text")))]);
    assert_eq!(entries(&t, Some(4), None)[0].tool, None);
    t.asked = Some(stored(&ChatMessage::Assistant { reasoning: None, text: None, tool_calls: vec![call] }));
    assert_eq!(entries(&t, Some(4), None)[0].tool.as_deref(), Some("read"));
}

#[test]
fn the_checkpoint_comes_before_the_turns_it_leaves_until_the_reader_passed_it() {
    let mut t = tail(vec![(0, "packet".into()), (7, stored(&ChatMessage::assistant_text("on")))]);
    t.checkpoint = Some((7, "summary".into()));
    let titles = |e: Vec<Entry>| e.into_iter().map(|e| (e.seq, e.title)).collect::<Vec<_>>();
    assert_eq!(
        titles(entries(&t, None, None)),
        [(0, "Task packet".into()), (7, "Checkpoint".into()), (7, String::new())]
    );
    t.messages.retain(|m| m.0 > 7);
    assert!(entries(&t, Some(7), None).is_empty(), "a reader past the checkpoint has it");
}
