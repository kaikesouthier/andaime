use super::faults::LAZY_TEXT;
use super::refusal::RetryAfter;
use super::*;
use crate::script::{Fault, Role, Rule, Script};
use serde_json::Value;

fn view(user: &str) -> View {
    View {
        model: "m".into(),
        system: "You are the planner.".into(),
        last_user: Some(user.into()),
        last_role: Some(Role::User),
        stream: true,
        include_usage: true,
        ..View::default()
    }
}

fn engine(script: &Script) -> Engine {
    Engine::new(Compiled::new(script).unwrap(), Instant::now())
}

fn plan(decision: Decision) -> Plan {
    match decision {
        Decision::Answer(plan) => *plan,
        Decision::Refuse(r) => panic!("refused: {r:?}"),
    }
}

fn refusal(decision: Decision) -> Refusal {
    match decision {
        Decision::Refuse(r) => r,
        Decision::Answer(plan) => panic!("answered: {plan:?}"),
    }
}

#[test]
fn the_first_matching_rule_answers_with_templates_filled_in() {
    let mut rule =
        Rule::new("task").reply(Reply::text("Doing {{task}} on {{model}}, turn {{turn}}, request {{request}}."));
    rule.user_regex = Some(r"Task (?P<task>T-\d+)".into());
    let mut script = Script { rules: vec![rule, Rule::new("any").reply(Reply::text("other"))], ..Script::default() };
    script.rules[1].system = Some("planner".into());
    let mut e = engine(&script);
    let p = plan(e.decide(&view("Task T-42, please"), 7, Instant::now()));
    assert_eq!(p.rule.as_deref(), Some("task"));
    assert_eq!(p.answer.text, "Doing T-42 on m, turn 0, request 7.");
    assert_eq!(p.answer.finish, "stop");
    let p = plan(e.decide(&view("no task here"), 8, Instant::now()));
    assert_eq!((p.rule.as_deref(), p.answer.text.as_str()), (Some("any"), "other"));
}

#[test]
fn every_matcher_must_hold() {
    let mut rule = Rule::new("r").reply(Reply::text("x"));
    rule.tools = vec!["add_tasks".into()];
    rule.tool_choice_required = Some(true);
    rule.last_message = Some(Role::Tool);
    rule.turn = Some(2);
    rule.tool_result = Some("PASSED".into());
    rule.model = Some("m".into());
    let script = Script { rules: vec![rule], ..Script::default() };
    let mut e = engine(&script);
    let mut v = View {
        tools: vec!["read".into(), "add_tasks".into()],
        forced: true,
        last_role: Some(Role::Tool),
        turn: 2,
        last_tool: Some("3 PASSED".into()),
        ..view("u")
    };
    assert_eq!(plan(e.decide(&v, 1, Instant::now())).outcome, Outcome::Ok);
    let changes: [fn(&mut View); 6] = [
        |v: &mut View| v.tools.clear(),
        |v: &mut View| v.forced = false,
        |v: &mut View| v.last_role = Some(Role::User),
        |v: &mut View| v.turn = 1,
        |v: &mut View| v.last_tool = None,
        |v: &mut View| v.model = "other".into(),
    ];
    for change in changes {
        let mut changed = v.clone();
        change(&mut changed);
        assert_eq!(plan(e.decide(&changed, 1, Instant::now())).outcome, Outcome::Fallback, "{changed:?}");
    }
    v.last_tool = Some("FAILED".into());
    assert_eq!(plan(e.decide(&v, 1, Instant::now())).outcome, Outcome::Fallback);
}

#[test]
fn the_rule_cursor_moves_on_good_turns_only() {
    let rule =
        Rule::new("seq").reply(Reply::text("one")).reply(Reply::text("two")).fault(Fault::new(FaultKind::Lazy).on([2]));
    let mut e = engine(&Script { rules: vec![rule], ..Script::default() });
    let texts: Vec<String> = (1..=4).map(|n| plan(e.decide(&view("u"), n, Instant::now())).answer.text).collect();
    assert_eq!(texts, ["one", LAZY_TEXT, "two", "two"], "the lazy turn is redone, and the last reply repeats");

    let mut cycling = Rule::new("cycle").reply(Reply::text("a")).reply(Reply::text("b"));
    cycling.cycle = true;
    let mut e = engine(&Script { rules: vec![cycling], ..Script::default() });
    let texts: Vec<String> = (1..=3).map(|n| plan(e.decide(&view("u"), n, Instant::now())).answer.text).collect();
    assert_eq!(texts, ["a", "b", "a"]);
}

#[test]
fn the_turn_cursor_follows_each_conversation() {
    let mut rule = Rule::new("turns").reply(Reply::text("first")).reply(Reply::text("second"));
    rule.cursor = Cursor::Turn;
    let mut e = engine(&Script { rules: vec![rule], ..Script::default() });
    let at = |turn| View { turn, ..view("u") };
    let mut texts = Vec::new();
    for turn in [0, 0, 1, 5] {
        texts.push(plan(e.decide(&at(turn), 1, Instant::now())).answer.text);
    }
    assert_eq!(texts, ["first", "first", "second", "second"]);
}

#[test]
fn faults_fire_on_their_sequence_and_http_faults_refuse() {
    let script = Script {
        faults: vec![Fault::new(FaultKind::RateLimit).every(3), Fault::http(502).on([4])],
        rules: vec![Rule::new("r").reply(Reply::text("x"))],
        ..Script::default()
    };
    let mut e = engine(&script);
    let outcomes: Vec<Outcome> = (1..=6)
        .map(|n| match e.decide(&view("u"), n, Instant::now()) {
            Decision::Answer(p) => p.outcome,
            Decision::Refuse(r) => r.outcome,
        })
        .collect();
    let (ok, limited, error) = (Outcome::Ok, Outcome::RateLimited, Outcome::HttpError);
    assert_eq!(outcomes, [ok, ok, limited, error, ok, limited]);
}

#[test]
fn a_fault_for_one_model_ignores_the_others() {
    let mut fault = Fault::new(FaultKind::ModelLimit).every(1);
    fault.model = Some("big".into());
    let script = Script { faults: vec![fault], ..Script::default() };
    let mut e = engine(&script);
    assert_eq!(plan(e.decide(&view("u"), 1, Instant::now())).outcome, Outcome::Fallback);
    let big = View { model: "big".into(), ..view("u") };
    let r = refusal(e.decide(&big, 2, Instant::now()));
    assert_eq!((r.status, r.outcome), (429, Outcome::ModelLimited));
    assert!(r.body.contains("provider_usage_limit_exceeded"));
}

#[test]
fn the_same_seed_fires_the_same_faults() {
    let run = |seed| {
        let script = Script {
            seed,
            faults: vec![
                Fault::new(FaultKind::RateLimit).probability(0.3),
                Fault::new(FaultKind::Lazy).probability(0.3),
            ],
            ..Script::default()
        };
        let mut e = engine(&script);
        (1..=200)
            .map(|n| match e.decide(&view("u"), n, Instant::now()) {
                Decision::Answer(p) => p.outcome,
                Decision::Refuse(r) => r.outcome,
            })
            .collect::<Vec<_>>()
    };
    let a = run(1);
    assert_eq!(a, run(1));
    assert_ne!(a, run(2));
    let limited = a.iter().filter(|o| **o == Outcome::RateLimited).count();
    assert!((40..=80).contains(&limited), "about 30% of 200: {limited}");
}

#[test]
fn answer_faults_bend_the_answer() {
    let reply = Reply::text("Writing it now, as asked.")
        .and_call("write", serde_json::json!({"path": "app.py", "content": "x = 1"}));
    let with = |kind: FaultKind| {
        let script = Script {
            rules: vec![Rule::new("w").reply(reply.clone()).fault(Fault::new(kind).every(1))],
            ..Script::default()
        };
        plan(engine(&script).decide(&view("u"), 1, Instant::now()))
    };
    let p = with(FaultKind::Empty);
    assert_eq!((p.outcome, p.answer.text.as_str(), p.answer.calls.len()), (Outcome::Empty, "", 0));
    let p = with(FaultKind::Lazy);
    assert_eq!((p.outcome, p.answer.calls.len(), p.answer.finish.as_str()), (Outcome::Lazy, 0, "stop"));
    let p = with(FaultKind::AbsolutePath);
    assert_eq!(p.outcome, Outcome::AbsolutePath);
    assert!(p.answer.calls[0].arguments.contains("\"/home/user/project/app.py\""), "{:?}", p.answer.calls);
    let p = with(FaultKind::MalformedArgs);
    assert_eq!(p.outcome, Outcome::MalformedArgs);
    assert!(serde_json::from_str::<Value>(&p.answer.calls[0].arguments).is_err());
    let p = with(FaultKind::Length);
    assert_eq!((p.outcome, p.answer.finish.as_str()), (Outcome::Length, "length"));
    let p = with(FaultKind::ContentFilter);
    assert_eq!((p.outcome, p.answer.calls.len()), (Outcome::ContentFilter, 0));
    let p = with(FaultKind::Drop);
    assert_eq!((p.outcome, p.cut), (Outcome::Dropped, Some(Cut::Half)));
}

#[test]
fn max_tokens_cuts_the_answer_with_finish_length() {
    let script = Script { rules: vec![Rule::new("long").reply(Reply::text("x".repeat(100)))], ..Script::default() };
    let v = View { max_tokens: Some(5), ..view("u") };
    let p = plan(engine(&script).decide(&v, 1, Instant::now()));
    assert_eq!((p.answer.text.len(), p.answer.finish.as_str(), p.outcome), (20, "length", Outcome::Length));
}

#[test]
fn the_start_limit_refuses_past_its_bucket() {
    let script = Script {
        start_limit: Some(StartLimit { per_sec: 2.0, burst: 1, retry_after_secs: None }),
        ..Script::default()
    };
    let start = Instant::now();
    let mut e = Engine::new(Compiled::new(&script).unwrap(), start);
    assert!(matches!(e.decide(&view("u"), 1, start), Decision::Answer(_)));
    let r = refusal(e.decide(&view("u"), 2, start + Duration::from_millis(100)));
    assert_eq!((r.status, r.outcome), (429, Outcome::StartLimited));
    assert_eq!(r.retry_after, Some(RetryAfter { secs: 1.0, date: false }));
    assert!(matches!(e.decide(&view("u"), 3, start + Duration::from_millis(500)), Decision::Answer(_)));
}

#[test]
fn retry_after_as_seconds_or_a_date() {
    let now = std::time::UNIX_EPOCH + Duration::from_secs(784_111_777);
    assert_eq!(retry_after_value(RetryAfter { secs: 2.0, date: false }, now), "2");
    assert_eq!(retry_after_value(RetryAfter { secs: 0.5, date: false }, now), "0.5");
    assert_eq!(retry_after_value(RetryAfter { secs: 10.0, date: true }, now), "Sun, 06 Nov 1994 08:49:47 GMT");
}

#[test]
fn an_html_error_page_has_a_title() {
    let mut fault = Fault::http(502).every(1);
    fault.html = true;
    let r = refusal(engine(&Script { faults: vec![fault], ..Script::default() }).decide(&view("u"), 1, Instant::now()));
    assert!(r.html && r.body.contains("<title>fake.andaime.test | 502: Bad gateway</title>"), "{}", r.body);
}
