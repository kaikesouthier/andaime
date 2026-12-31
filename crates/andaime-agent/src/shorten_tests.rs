use super::*;
use serde_json::json;

/// One call: its id, tool and arguments.
type Call<'a> = (&'a str, &'a str, Value);

fn answer(calls: &[Call<'_>]) -> ChatMessage {
    ChatMessage::Assistant {
        reasoning: Some("thought ".repeat(500)),
        text: None,
        tool_calls: calls
            .iter()
            .map(|(id, name, arguments)| ToolCall {
                id: (*id).into(),
                name: (*name).into(),
                arguments: arguments.to_string(),
            })
            .collect(),
    }
}

/// A turn with one call and its result.
fn turn(id: &str, name: &str, arguments: Value, result: impl Into<String>) -> [ChatMessage; 2] {
    [answer(&[(id, name, arguments)]), ChatMessage::tool_text(id, result.into())]
}

/// Lines `from` to `to` of a file as `read` shows them, 108 bytes each.
fn lines(from: usize, to: usize) -> String {
    (from..=to).map(|n| format!("{n:>6}\t{}\n", "x".repeat(100))).collect()
}

fn read(id: &str, path: &str, from: usize, to: usize) -> [ChatMessage; 2] {
    turn(id, "read", json!({"path": path, "offset": from}), lines(from, to))
}

fn talk(turns: &[[ChatMessage; 2]]) -> Vec<ChatMessage> {
    std::iter::once(ChatMessage::user_text("the task")).chain(turns.iter().flatten().cloned()).collect()
}

/// `messages` shortened by `over` bytes in one step, as when only the newest made them too long.
fn by(over: usize, messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let all = bytes_of(messages, false);
    let mut request = Shortened::new(messages, all, false);
    request.shorten(messages.len(), all - over, all - over);
    assert_eq!(request.size, bytes_of(&request.out, false));
    request.out
}

fn contents(messages: &[ChatMessage]) -> Vec<&str> {
    messages.iter().filter_map(result).collect()
}

fn arguments(message: &ChatMessage) -> Vec<Value> {
    let ChatMessage::Assistant { tool_calls, .. } = message else { panic!("{message:?}") };
    tool_calls.iter().map(|call| serde_json::from_str(&call.arguments).expect("valid JSON")).collect()
}

#[test]
fn the_oldest_results_go_first_and_only_as_many_as_needed() {
    let messages = talk(&[
        turn("1", "shell", json!({"command": "a"}), "x".repeat(20_000)),
        turn("2", "shell", json!({"command": "b"}), "x".repeat(100)),
        turn("3", "shell", json!({"command": "c"}), "x".repeat(20_000)),
        turn("4", "shell", json!({"command": "d"}), "x".repeat(20_000)),
    ]);
    let bytes = bytes_of(&messages, false);
    assert!(bytes < 61_000, "reasoning is not replayed by default: {bytes}");
    assert_eq!(fit(messages.clone(), 0, bytes, false).unwrap(), messages, "nothing to do");

    let fitted = fit(messages.clone(), 5_000, bytes, false).unwrap();
    let shown = contents(&fitted);
    assert!(shown[0].contains("20000 characters left out."), "{}", shown[0]);
    assert_eq!((shown[1].len(), shown[2].len(), shown[3].len()), (100, 20_000, 20_000));
    assert_eq!(fitted[0], messages[0], "the task stays");
    assert_eq!(fitted.len(), messages.len(), "every call keeps its result");

    // The newest result gives up its middle only once every older one is gone.
    let fitted = fit(messages, 0, 15_000, false).unwrap();
    let shown = contents(&fitted);
    assert!(shown[2].contains("20000 characters left out."));
    assert!(shown[3].starts_with("xxx") && shown[3].ends_with("xxx"));
    assert!(shown[3].contains("characters are left out here"), "{}", shown[3].len());
    assert!((14_000..=15_000).contains(&bytes_of(&fitted, false)), "{}", bytes_of(&fitted, false));
}

#[test]
fn replayed_reasoning_counts_and_is_never_cut() {
    let messages = talk(&[
        turn("1", "shell", json!({"command": "a"}), "x".repeat(5_000)),
        turn("2", "shell", json!({"command": "b"}), "x".repeat(5_000)),
    ]);
    // `answer` gives each assistant 4,000 bytes of reasoning.
    let plain = bytes_of(&messages, false);
    let replay = bytes_of(&messages, true);
    assert_eq!(replay, plain + 2 * 4_000);
    assert_eq!(fit(messages.clone(), 0, replay, true).unwrap(), messages, "all of it fits as sent");

    let limit = replay - 100;
    let fitted = fit(messages.clone(), 0, limit, true).unwrap();
    assert!(bytes_of(&fitted, true) <= limit, "{}", bytes_of(&fitted, true));
    assert!(bytes_of(&fitted, false) < plain, "other text is shortened instead");
    for (before, after) in messages.iter().zip(&fitted) {
        if let ChatMessage::Assistant { reasoning: before, .. } = before {
            let ChatMessage::Assistant { reasoning: after, .. } = after else { panic!("still an assistant") };
            assert_eq!(after, before, "replayed reasoning stays byte for byte");
        }
    }

    // Reasoning that cannot fit is never cut: the request does not fit on a replay route, while
    // the same conversation on a non-replay route still fits by shortening its results.
    assert!(fit(messages.clone(), 0, 1_000, true).is_none());
    assert!(fit(messages, 0, 1_000, false).is_some());
}

#[test]
fn what_later_calls_replaced_goes_before_anything_else() {
    let delete = json!({"changes": [{"op": "delete", "path": "src/c.rs"}, {"op": "edit", "path": "src/b.rs"}]});
    let messages = talk(&[
        turn("1", "shell", json!({"command": "ls"}), "old and long ".repeat(500)),
        read("2", "src/a.rs", 1, 50),
        read("3", "./src/a.rs", 40, 90),
        read("4", "src/b.rs", 1, 50),
        read("5", "src/c.rs", 1, 50),
        read("6", "src/d.rs", 7, 50),
        turn("7", "shell", json!({"command": "npm test"}), "3 tests fail ".repeat(100)),
        turn("8", "write", json!({"path": "src/d.rs", "content": "short"}), "Updated src/d.rs (1 line)."),
        turn("9", "apply_patch", delete, "Applied 2 changes:"),
        turn("10", "shell", json!({"command": "npm test"}), "2 tests fail ".repeat(100)),
        read("11", "src/a.rs", 1, 60),
    ]);
    let fitted = by(1, &messages);
    let gone: Vec<usize> = contents(&fitted)
        .iter()
        .enumerate()
        .filter(|(_, content)| content.contains("a later call of yours replaced this"))
        .map(|(at, _)| at)
        .collect();
    // Lines read again, a file removed, one written anew, and the tests that ran again. Not the
    // lines 61 to 90, nor a file that was only edited.
    assert_eq!(gone, [1, 4, 5, 6]);
    assert_eq!(newest_files(&messages), [21, 7], "the last read, and the one of b.rs");
    assert_eq!(fitted.iter().zip(&messages).filter(|(a, b)| a != b).count(), gone.len(), "the rest is whole");
}

#[test]
fn what_is_on_the_disk_goes_next_then_old_output_then_the_files_it_read() {
    let patch = json!({"changes": [
        {"op": "edit", "path": "src/b.rs", "old_string": "x".repeat(900), "new_string": "y".repeat(900)},
        {"op": "move", "path": "src/c.rs", "to": "src/d.rs"},
    ]});
    let messages = talk(&[
        read("1", "src/a.rs", 1, 50),
        turn("2", "write", json!({"path": "src/new.rs", "content": "w\n".repeat(4_000)}), "Created src/new.rs."),
        turn("3", "shell", json!({"command": "ls"}), "o".repeat(5_000)),
        turn("4", "apply_patch", patch, "Applied 2 changes:\n1. edited src/b.rs (+1 -1)"),
        turn("5", "write", json!({"path": "no/a.rs", "content": "f".repeat(5_000)}), "Error: outside the lease"),
        turn("6", "shell", json!({"command": "npm test"}), "e".repeat(4_000)),
        read("7", "src/b.rs", 1, 50),
        turn("8", "shell", json!({"command": "git diff"}), "ok"),
    ]);
    let fitted = by(10_000, &messages);
    assert_eq!(
        arguments(&fitted[3]),
        [json!({"path": "src/new.rs", "content": "[andaime: 8000 characters left out; they are in the file]"})]
    );
    assert_eq!(fitted.iter().zip(&messages).filter(|(a, b)| a != b).count(), 1, "that is enough");

    // Then old output, though the file it read is older; and that before a test that just failed.
    let shown = |fitted: &[ChatMessage]| -> Vec<bool> {
        [0, 2, 5, 6].iter().map(|at| contents(fitted)[*at].contains("left out. Call again")).collect()
    };
    assert_eq!(shown(&by(16_000, &messages)), [false, true, false, false]);
    assert_eq!(shown(&by(20_000, &messages)), [true, true, false, false]);
    assert_eq!(shown(&by(25_000, &messages)), [true, true, true, false]);

    // As short as it gets: a text that no file has keeps its ends, and every call its result.
    let least = shortest(&messages, false);
    assert_eq!(least.len(), messages.len());
    let changes = &arguments(&least[7])[0]["changes"];
    assert_eq!((&changes[0]["path"], &changes[1]["to"]), (&json!("src/b.rs"), &json!("src/d.rs")));
    assert!(has_note(&changes[0]["old_string"]) && has_note(&changes[0]["new_string"]));
    let failed = arguments(&least[9])[0]["content"].as_str().unwrap().to_owned();
    assert!(failed.starts_with("fff") && failed.ends_with("fff") && failed.len() <= SMALL, "{failed}");
    assert!(bytes_of(&least, false) < 2_000, "{}", bytes_of(&least, false));
}

/// A file of 60 functions, about 6,000 bytes, as `read` shows it.
fn source(id: &str, path: &str) -> [ChatMessage; 2] {
    let lines = (1..=120).map(|n| {
        if n % 2 == 1 { format!("{n:>6}\tdef f{n}():\n") } else { format!("{n:>6}\t    {}\n", "x".repeat(80)) }
    });
    turn(id, "read", json!({"path": path}), lines.collect::<String>())
}

#[test]
fn a_file_that_goes_leaves_what_it_defines_and_then_a_line() {
    let messages = talk(&[source("1", "a.py"), source("2", "b.py"), source("3", "c.py"), source("4", "d.py")]);
    let fitted = by(8_000, &messages);
    let shown = contents(&fitted);
    for (at, path) in [(0, "a.py"), (1, "b.py")] {
        assert!(shown[at].starts_with(outline::START) && shown[at].contains(path), "{}", shown[at]);
        assert!(shown[at].contains("\n1\tdef f1():") && shown[at].len() < 1_600, "{}", shown[at]);
    }
    assert_eq!((shown[2], shown[3]), (contents(&messages)[2], contents(&messages)[3]));
    // The outlines go too when even they are too much, the oldest first.
    let fitted = by(bytes_of(&messages, false) - 8_500, &messages);
    let shown = contents(&fitted);
    assert!(shown[0].contains("left out. Call again") && shown[2].starts_with(outline::START), "{shown:?}");
    let least = shortest(&messages, false);
    assert!(contents(&least)[..3].iter().all(|shown| shown.contains("left out. Call again")));
}

#[test]
fn an_agent_that_reads_the_same_in_circles_is_told_so() {
    let files = ["a.py", "b.py", "c.py", "d.py"];
    let mut turns: Vec<_> = (0..12).map(|n| source(&format!("c{n}"), files[n % 4])).collect();
    let advised = |turns: &[[ChatMessage; 2]], limit: usize| -> Vec<usize> {
        let fitted = fit(talk(turns), 0, limit, false).unwrap();
        assert!(bytes_of(&fitted, false) <= limit);
        let circles = |shown: &&str| shown.contains("and it has not changed");
        contents(&fitted).iter().enumerate().filter(|(_, shown)| circles(shown)).map(|(at, _)| at).collect()
    };
    assert!(!in_circles(&talk(&turns[..11])) && in_circles(&talk(&turns)), "the third time for each of four files");
    let sent = fit(talk(&turns), 0, 20_000, false).unwrap();
    assert!(contents(&sent)[11].contains("You have read this 3 times"), "{}", contents(&sent)[11]);
    assert!(advised(&turns, 200_000).is_empty(), "all of it fits");
    // An edit makes it worth another look.
    let edit = json!({"path": "a.py", "old_string": "x", "new_string": "y"});
    turns.push(turn("e", "edit", edit, "Edited a.py: 1 replacement at line 3."));
    turns.push(source("again", "a.py"));
    assert!(!advised(&turns, 20_000).contains(&13));
}

#[test]
fn a_long_text_of_the_newest_answer_goes_before_what_no_model_has_seen() {
    let page = json!({"path": "src/page.tsx", "content": "p".repeat(40_000)});
    let mut messages = talk(&[turn("1", "write", page.clone(), "Created src/page.tsx.")]);
    assert_eq!(arguments(&fit(messages.clone(), 0, 41_000, false).unwrap()[1])[0], page);
    let fitted = fit(messages.clone(), 0, 30_000, false).unwrap();
    assert!(has_note(&arguments(&fitted[1])[0]), "it is on the disk");

    messages.pop();
    messages.push(ChatMessage::tool_text("1", "Error: the disk is full"));
    if let ChatMessage::Assistant { text, .. } = &mut messages[1] {
        *text = Some("t".repeat(20_000));
    }
    let fitted = fit(messages, 0, 30_000, false).unwrap();
    let ChatMessage::Assistant { text: Some(text), .. } = &fitted[1] else { panic!() };
    assert!(text.contains("characters are left out here") && text.len() <= SMALL);
    assert_eq!(contents(&fitted), ["Error: the disk is full"]);
}

#[test]
fn a_growing_conversation_keeps_its_start_the_same_over_several_turns() {
    // An agent that reads, changes and tests: about 4,000 bytes a turn, in room for 45,000.
    let turns: Vec<[ChatMessage; 2]> = (0..60)
        .map(|n| {
            let (id, file) = (format!("c{n}"), format!("src/{}.rs", n % 7));
            match n % 3 {
                0 => read(&id, &file, 1, 70),
                1 => {
                    let edit = json!({"path": file, "old_string": "a".repeat(700), "new_string": "b".repeat(700)});
                    turn(&id, "edit", edit, format!("Edited {file}: 1 replacement at line 3."))
                }
                _ => turn(&id, "shell", json!({"command": format!("npm test {n}")}), "t".repeat(3_000)),
            }
        })
        .collect();
    let (fixed, limit) = (40_000, 85_000);
    let mut before = Vec::new();
    let mut anew = 0;
    for n in 1..=turns.len() {
        let sent = fit(talk(&turns[..n]), fixed, limit, false).unwrap();
        assert!(fixed + bytes_of(&sent, false) <= limit);
        assert_eq!(contents(&sent).last(), contents(&talk(&turns[..n])).last(), "the newest stays whole");
        anew += usize::from(!sent.starts_with(&before));
        before = sent;
    }
    assert!((3..=60 / 3).contains(&anew), "the start changed {anew} times in 60 turns");
}

#[test]
fn of_several_new_results_the_longest_give_up_the_most() {
    let calls: Vec<Call<'_>> = ["1", "2", "3"].map(|id| (id, "shell", json!({"command": id}))).to_vec();
    let messages = vec![
        ChatMessage::user_text("task"),
        answer(&calls),
        ChatMessage::tool_text("1", "x".repeat(5_000)),
        ChatMessage::tool_text("2", "x".repeat(90_000)),
        ChatMessage::tool_text("3", "x".repeat(40_000)),
    ];
    let fitted = fit(messages, 0, 65_000, false).unwrap();
    let lengths: Vec<usize> = contents(&fitted).iter().map(|c| c.len()).collect();
    assert_eq!(lengths[0], 5_000);
    assert!(lengths[1].abs_diff(lengths[2]) < 20, "{lengths:?}");
    assert!((64_000..=65_000).contains(&bytes_of(&fitted, false)), "{lengths:?}");
}

#[test]
fn a_request_whose_task_is_too_long_does_not_fit() {
    let mut messages = talk(&[read("1", "a", 1, 80), read("2", "b", 1, 80)]);
    messages[0] = ChatMessage::user_text("t".repeat(50_000));
    assert_eq!(fit(messages.clone(), 0, 50_000, false), None);
    assert_eq!(fit(messages.clone(), 50_000, 100_000, false), None);
    assert!(fit(messages.clone(), 0, 51_500, false).is_some());
    assert!((50_500..51_500).contains(&bytes_of(&shortest(&messages, false), false)));
    assert_eq!(fit(vec![messages[0].clone()], 0, 40_000, false), None);
}

#[test]
fn a_cut_never_splits_a_character() {
    for size in 4_990..5_010 {
        let text = "é✓".repeat(size);
        let cut = ends(&text, 4_000, " Ask for that part alone if you need it.");
        assert!(cut.len() <= 4_000 && cut.starts_with('é') && cut.ends_with('✓'), "{}", cut.len());
    }
    assert!(ends(&"y".repeat(5_000), 10, "").contains("5000 characters"));
}

#[test]
fn only_a_text_that_is_the_note_counts_as_one() {
    let note = format!("{}8661{}", NOTE.0, NOTE.1);
    assert!(has_note(&json!({"path": "a", "content": format!("{note}\n")})));
    assert!(has_note(&json!({"changes": [{"op": "write", "path": "a", "content": note.clone()}]})));
    assert!(!has_note(&json!({"path": "a", "content": format!("a file about {note} and more")})));
    assert!(!has_note(&json!({"path": "a", "limit": 3})));
}
