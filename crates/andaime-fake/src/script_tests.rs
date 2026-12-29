use super::*;

const LINKSHORT: &str = include_str!("../../../examples/fake/linkshort.toml");

fn invalid(text: &str) -> (String, String) {
    match Script::from_toml(text) {
        Err(ScriptError::Invalid { at, problem }) => (at, problem),
        other => panic!("expected an invalid script, got {other:?}"),
    }
}

fn rule(body: &str) -> String {
    format!("[[rule]]\nname = \"r\"\n{body}\n")
}

#[test]
fn the_linkshort_example_parses() {
    let script = Script::from_toml(LINKSHORT).unwrap();
    let names: Vec<&str> = script.rules.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        ["plan-done", "plan", "build-finish", "build-failed", "build-test", "build-store", "build-codes"]
    );
    assert_eq!(script.faults.len(), 8);
    let plan = &script.rules[1];
    assert_eq!(plan.replies[0].calls[0].name, "add_tasks");
    let tasks = plan.replies[0].calls[0].arguments.as_ref().unwrap()["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[1]["done_test"], "python3 -m unittest -v codes");
    let store = &script.rules[5].replies[0].calls[0];
    let content = store.arguments.as_ref().unwrap()["content"].as_str().unwrap();
    assert!(content.starts_with("\"\"\"An in-memory link store") && content.contains("unittest.main()"));
    assert_eq!(script.start_limit.as_ref().map(|l| l.per_sec), Some(2.0));
}

#[test]
fn a_script_in_code_equals_its_toml() {
    let toml = r#"
            seed = 3
            [[rule]]
            name = "w"
            user = "write"
            [[rule.reply]]
            text = "ok"
            [[rule.reply.call]]
            name = "write"
            arguments = { path = "a.py" }
            [[fault]]
            kind = "lazy"
            every = 2
        "#;
    let mut w = Rule::new("w").reply(Reply::text("ok").and_call("write", serde_json::json!({"path": "a.py"})));
    w.user = Some("write".into());
    let built =
        Script { seed: 3, rules: vec![w], faults: vec![Fault::new(FaultKind::Lazy).every(2)], ..Script::default() };
    assert_eq!(Script::from_toml(toml).unwrap(), built);
    let json = serde_json::to_string(&built).unwrap();
    assert_eq!(Script::from_json(&json).unwrap(), built, "{json}");
}

#[test]
fn unknown_keys_and_bad_types_name_the_key_and_line() {
    let e = Script::from_toml("[[rule]]\nname = \"r\"\nusr = \"typo\"\n").unwrap_err().to_string();
    assert!(e.contains("usr") && e.contains("line 3"), "{e}");
    let e = Script::from_toml("[[fault]]\nkind = \"meteor\"\nevery = 1\n").unwrap_err().to_string();
    assert!(e.contains("meteor") && e.contains("rate_limit"), "{e}");
    let e = Script::from_toml("seed = \"seven\"").unwrap_err().to_string();
    assert!(e.contains("seed"), "{e}");
    let e = Script::from_toml("[[rule]]\n[[rule.reply]]\ntext = \"x\"\n").unwrap_err().to_string();
    assert!(e.contains("missing field `name`"), "{e}");
}

#[test]
fn rules_are_checked_where_they_are() {
    let reply = "[[rule.reply]]\ntext = \"x\"";
    let (at, problem) = invalid(&rule(&format!("user_regex = '(unclosed'\n{reply}")));
    assert_eq!(at, "rule[0] \"r\".user_regex");
    assert!(problem.contains("unclosed"), "{problem}");
    let (at, problem) = invalid(&rule(&format!("first_user_regex = '(?P<model>x)'\n{reply}")));
    assert_eq!(at, "rule[0] \"r\".first_user_regex");
    assert!(problem.contains("built-in"), "{problem}");
    let (at, problem) = invalid(&rule("[[rule.reply]]\ntext = \"for {{task}}\""));
    assert_eq!(at, "rule[0] \"r\".reply[0].text");
    assert!(problem.contains("{{task}}") && problem.contains("model"), "{problem}");
    assert!(
        Script::from_toml(&rule("user_regex = '(?P<task>T-\\d+)'\n[[rule.reply]]\ntext = \"for {{task}}\"")).is_ok()
    );
    let (at, _) = invalid(&rule(""));
    assert_eq!(at, "rule[0] \"r\"");
    let (at, problem) = invalid(&format!("{}{}", rule(reply), rule(reply)));
    assert_eq!((at.as_str(), problem.as_str()), ("rule[1].name", "\"r\" is already the name of rule[0]"));
    let (at, _) = invalid("[[rule]]\nname = \" \"\n[[rule.reply]]\ntext = \"x\"");
    assert_eq!(at, "rule[0].name");
    let (at, _) = invalid(&rule("[[rule.reply]]\nfinish_reason = \"done\""));
    assert_eq!(at, "rule[0] \"r\".reply[0].finish_reason");
}

#[test]
fn calls_are_checked() {
    let call = |body: &str| rule(&format!("[[rule.reply]]\n[[rule.reply.call]]\n{body}"));
    let (at, problem) = invalid(&call("name = \"w\"\narguments = { a = 1 }\narguments_json = '{}'"));
    assert_eq!(at, "rule[0] \"r\".reply[0].call[0].arguments");
    assert!(problem.contains("not both"), "{problem}");
    let (at, _) = invalid(&call("name = \"\""));
    assert_eq!(at, "rule[0] \"r\".reply[0].call[0].name");
    let (at, problem) = invalid(&call("name = \"w\"\narguments = { path = \"{{nope}}\" }"));
    assert_eq!(at, "rule[0] \"r\".reply[0].call[0].arguments");
    assert!(problem.contains("{{nope}}"), "{problem}");
    let (at, _) = invalid(&call("name = \"w\"\narguments_json = '{\"a\": \"{{nope}}\"}'"));
    assert_eq!(at, "rule[0] \"r\".reply[0].call[0].arguments_json");
    assert!(
        Script::from_toml(&call("name = \"w\"\narguments_json = '{\"broken\": '")).is_ok(),
        "raw text need not be JSON"
    );
    let e = Script::from_json(r#"{"rule": [{"name": "r", "reply": [{"call": [{"name": "w", "arguments": [1]}]}]}]}"#)
        .unwrap_err();
    assert!(e.to_string().contains("must be a table"), "{e}");
}

#[test]
fn faults_need_one_trigger_and_their_own_parameters() {
    let fault = |body: &str| invalid(&format!("[[fault]]\n{body}"));
    assert_eq!(fault("kind = \"lazy\""), ("fault[0]".into(), "set exactly one of probability, every and on".into()));
    assert_eq!(fault("kind = \"lazy\"\nevery = 2\non = [1]").0, "fault[0]");
    assert_eq!(fault("kind = \"lazy\"\nprobability = 1.5").0, "fault[0].probability");
    assert_eq!(fault("kind = \"lazy\"\nevery = 0").0, "fault[0].every");
    assert_eq!(fault("kind = \"lazy\"\non = [0, 2]").0, "fault[0].on");
    assert_eq!(
        fault("kind = \"rate_limit\"\nevery = 1\nstatus = 500"),
        ("fault[0].status".into(), "is not a parameter of kind = \"rate_limit\"".into())
    );
    assert_eq!(fault("kind = \"http_error\"\nevery = 1").0, "fault[0].status");
    assert_eq!(fault("kind = \"http_error\"\nevery = 1\nstatus = 200").0, "fault[0].status");
    assert_eq!(fault("kind = \"token_rate\"\nevery = 1").0, "fault[0].tokens_per_sec");
    assert_eq!(fault("kind = \"token_rate\"\nevery = 1\ntokens_per_sec = 0").0, "fault[0].tokens_per_sec");
    assert_eq!(fault("kind = \"slow_first_token\"\nevery = 1").0, "fault[0].delay_ms");
    assert_eq!(fault("kind = \"absolute_path\"\nevery = 1\nprefix = \"home\"").0, "fault[0].prefix");
    assert_eq!(fault("kind = \"rate_limit\"\nevery = 1\nretry_after_secs = -1").0, "fault[0].retry_after_secs");
    let (at, _) = invalid(&rule("[[rule.reply]]\ntext = \"x\"\n[[rule.fault]]\nkind = \"drop\""));
    assert_eq!(at, "rule[0] \"r\".fault[0]");
}

#[test]
fn settings_are_checked() {
    assert_eq!(invalid("[stream]\nchunk_chars = 0").0, "stream.chunk_chars");
    assert_eq!(invalid("[stream]\ntokens_per_sec = -1.0").0, "stream.tokens_per_sec");
    assert_eq!(invalid("[start_limit]\nper_sec = 0").0, "start_limit.per_sec");
    assert_eq!(invalid("[start_limit]\nper_sec = 2\nburst = 0").0, "start_limit.burst");
    assert_eq!(invalid("concurrency_limit = 0").0, "concurrency_limit");
    assert_eq!(invalid("models = [\"\"]").0, "models[0]");
    let (at, problem) = invalid("[fallback]\ntext = \"{{task}}\"");
    assert_eq!(at, "fallback.text");
    assert!(problem.contains("{{task}}"), "{problem}");
    assert!(Script::from_toml("[fallback]\ntext = \"{{model}} {{turn}}\"").is_ok());
    assert!(Script::from_toml("").is_ok(), "an empty script answers everything with the fallback");
}
