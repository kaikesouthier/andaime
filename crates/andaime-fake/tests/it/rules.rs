//! Rules matched against real client requests, templates, sequences and seeded faults.

use crate::common::*;
use andaime_core::{ChatMessage, ToolCall, ToolChoice};
use andaime_fake::{Cursor, Fault, FaultKind, Outcome, Reply, Role, Rule, Script};
use serde_json::{Value, json};

/// A builder's second request: it wrote a file, and the result came back.
fn after_write(result: &str) -> andaime_core::ChatRequest {
    let mut req = request("Task T-7: write store.py");
    req.messages.push(ChatMessage::Assistant {
        reasoning: None,
        text: None,
        tool_calls: vec![ToolCall { id: "c1".into(), name: "write".into(), arguments: "{}".into() }],
    });
    req.messages.push(ChatMessage::tool_text("c1", result));
    req
}

#[tokio::test]
async fn rules_match_on_what_the_client_sends() {
    let named = |name: &str| Rule::new(name).reply(Reply::text(name));
    let mut by_model = named("model");
    by_model.model = Some("fake-small".into());
    let mut by_system = named("system");
    by_system.system_regex = Some("^You are a (?P<role>planner)".into());
    let mut by_result = named("tool-result");
    by_result.tool_result = Some("Created store.py".into());
    by_result.last_message = Some(Role::Tool);
    by_result.turn = Some(1);
    let mut by_choice = named("required");
    by_choice.tool_choice_required = Some(true);
    let mut by_tools = named("tools");
    by_tools.tools = vec!["add_tasks".into()];
    let mut by_user = named("user");
    by_user.user = Some("T-7".into());
    let script =
        Script { rules: vec![by_model, by_system, by_result, by_choice, by_tools, by_user], ..Script::default() };
    let fake = fake(script).await;
    let client = client(&fake);
    let answer = |req| {
        let client = &client;
        async move { text_of(&events(client, req).await.unwrap()) }
    };

    let mut req = request("hi");
    req.model = "fake-small".into();
    assert_eq!(answer(req).await, "model");
    let mut req = request("hi");
    req.system = "You are a planner.".into();
    assert_eq!(answer(req).await, "system");
    assert_eq!(answer(after_write("Created store.py (3 lines, 40 bytes).")).await, "tool-result");
    let mut req = request("hi");
    req.tool_choice = ToolChoice::Required;
    assert_eq!(answer(req).await, "required");
    let mut req = request("hi");
    req.tools.push(andaime_core::ToolSpec {
        name: "add_tasks".into(),
        description: "Add tasks.".into(),
        parameters: Value::Null,
    });
    assert_eq!(answer(req).await, "tools");
    assert_eq!(answer(request("Task T-7")).await, "user");
    assert_eq!(answer(after_write("Error: no such directory")).await, "user", "falls through to the user rule");
    assert!(answer(request("nothing matches")).await.starts_with("This is andaime-fake"));
    assert_eq!(fake.stats().count(Outcome::Fallback), 1);
}

#[tokio::test]
async fn one_rule_serves_many_agents_through_templates() {
    let mut rule =
        Rule::new("builder").reply(Reply::text("On it.").and_call(
            "write",
            json!({"path": "src/{{task}}.py", "content": "# {{task}} for {{model}}, turn {{turn}}\n"}),
        ));
    rule.first_user_regex = Some(r"Task (?P<task>T-\d+)".into());
    let fake = fake(Script { rules: vec![rule], ..Script::default() }).await;
    let client = client(&fake);
    for task in ["T-1", "T-22"] {
        let reply = turn(&client, request(&format!("Task {task}: build it"))).await.unwrap();
        let args: Value = serde_json::from_str(&reply.calls[0].arguments).unwrap();
        assert_eq!(
            args,
            json!({"path": format!("src/{task}.py"), "content": format!("# {task} for fake-large, turn 0\n")})
        );
    }
    // The task packet stays the first user message when a reminder follows it.
    let mut req = request("Task T-5: build it");
    req.messages.push(ChatMessage::user_text("Continue: act now with a tool call."));
    let reply = turn(&client, req).await.unwrap();
    assert!(reply.calls[0].arguments.contains("src/T-5.py"));
}

#[tokio::test]
async fn a_rule_walks_its_replies_in_order() {
    let mut seq = Rule::new("seq")
        .reply(Reply::call("write", json!({"path": "a.py"})))
        .reply(Reply::call("shell", json!({"command": "python3 -m unittest"})))
        .reply(Reply::call("finish", json!({"summary": "done"})));
    seq.faults.push(Fault::new(FaultKind::Empty).on([2]));
    let fake = fake(Script { rules: vec![seq], ..Script::default() }).await;
    let client = client(&fake);
    let mut names = Vec::new();
    for _ in 0..5 {
        names.push(match turn(&client, request("x")).await {
            Ok(reply) => reply.calls[0].name.clone(),
            Err(bad) => format!("{:?}", bad.kind),
        });
    }
    assert_eq!(names, ["write", "Empty", "shell", "finish", "finish"], "an empty turn is redone with the same reply");

    let mut by_turn = Rule::new("turns").reply(Reply::text("first")).reply(Reply::text("second"));
    by_turn.cursor = Cursor::Turn;
    let turns = crate::common::fake(Script { rules: vec![by_turn], ..Script::default() }).await;
    let turns = crate::common::client(&turns);
    assert_eq!(text_of(&events(&turns, request("x")).await.unwrap()), "first");
    assert_eq!(text_of(&events(&turns, after_write("ok")).await.unwrap()), "second");
    assert_eq!(text_of(&events(&turns, request("y")).await.unwrap()), "first", "each conversation on its own");
}

#[tokio::test]
async fn faults_fire_on_every_nth_request() {
    let script = Script {
        faults: vec![Fault::new(FaultKind::RateLimit).every(3)],
        rules: vec![Rule::new("w").reply(Reply::text("ok"))],
        ..Script::default()
    };
    let fake = fake(script).await;
    let client = client(&fake);
    for _ in 0..7 {
        let _ = turn(&client, request("x")).await;
    }
    let limited: Vec<usize> =
        outcomes(&fake).iter().enumerate().filter(|(_, o)| **o == Outcome::RateLimited).map(|(i, _)| i + 1).collect();
    assert_eq!(limited, [3, 6]);
}

#[tokio::test]
async fn seeded_runs_repeat() {
    async fn run(seed: u64) -> Vec<Outcome> {
        let script = Script {
            seed,
            faults: vec![
                Fault::new(FaultKind::RateLimit).probability(0.2),
                Fault::http(503).probability(0.1),
                Fault::new(FaultKind::Lazy).probability(0.2),
                Fault::new(FaultKind::Drop).probability(0.1),
            ],
            rules: vec![Rule::new("w").reply(Reply::call("write", json!({"path": "a.py", "content": "x = 1\n"})))],
            ..Script::default()
        };
        let fake = fake(script).await;
        let client = client(&fake);
        for _ in 0..40 {
            let _ = turn(&client, request("x")).await;
        }
        outcomes(&fake)
    }
    let first = run(42).await;
    assert_eq!(first, run(42).await);
    assert_ne!(first, run(43).await);
    for outcome in [Outcome::Ok, Outcome::RateLimited, Outcome::Lazy] {
        assert!(first.contains(&outcome), "{outcome} in {first:?}");
    }
}
