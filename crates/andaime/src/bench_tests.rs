use super::args::parse_duration;
use super::report::Dist;
use super::sample::Class;
use super::*;
use andaime_controller::config::Config;
use andaime_fake::{FakeHandle, FakeServer, Fault, FaultKind, Reply, Rule, Script, StartLimit, TEST_KEY};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

const KEY_VAR: &str = "ANDAIME_BENCH_TEST_KEY";

/// A config with one provider on `fake`, limited to `max_rps` starts a second.
fn config(fake: &FakeHandle, max_rps: f64, burst: u32) -> (Config, Env) {
    let text = format!(
        "[providers.fake]\nbase_url = \"{}\"\napi_key_env = \"{KEY_VAR}\"\nmodel = \"fake-large\"\n\
             [providers.fake.limits]\nmax_rps = {max_rps:.1}\nburst = {burst}\n",
        fake.base_url()
    );
    let env = Env::new(HashMap::from([(KEY_VAR.to_owned(), TEST_KEY.to_owned())]));
    (Config::parse(&text).unwrap(), env)
}

fn settings(phases: &[Phase]) -> Settings {
    let step = Duration::from_millis(1000);
    Settings {
        phases: phases.to_vec(),
        step_secs: step.as_secs_f64(),
        step,
        pause_secs: 0.3,
        pause: Duration::from_millis(300),
        rates: vec![1.0, 60.0],
        ramp: vec![1, 2, 6],
        samples: 3,
        max_tokens: 64,
        stop_error_rate: 0.95,
        max_requests: 500,
    }
}

fn record() -> Reply {
    Reply::call("record", serde_json::json!({"note": "Scaffolding holds workers and materials up the walls."}))
}

async fn run_on(script: Script, phases: &[Phase], max_rps: f64, burst: u32) -> (Report, FakeHandle) {
    let (_, fake) = FakeServer::start(script).await.unwrap();
    let (cfg, env) = config(&fake, max_rps, burst);
    let targets = targets(&cfg, &env, &[], &[]).unwrap();
    let report = bench(targets, settings(phases), CancellationToken::new()).await;
    (report, fake)
}

#[tokio::test]
async fn every_phase_measures_a_fake_provider() {
    let mut script = Script {
        start_limit: Some(StartLimit { per_sec: 20.0, burst: 10, retry_after_secs: None }),
        concurrency_limit: Some(2),
        rules: vec![Rule::new("record").reply(record())],
        ..Script::default()
    };
    script.stream.first_token_ms = 400;
    script.stream.tokens_per_sec = 300.0;
    let (report, fake) = run_on(script, &[Phase::Speed, Phase::Rate, Phase::Concurrency, Phase::Retry], 10.0, 4).await;
    let m = &report.providers[0].models[0];
    assert_eq!(m.model, "fake-large");

    let speed = m.speed.as_ref().unwrap();
    assert_eq!((speed.samples, speed.replies.get(&Class::Good)), (3, Some(&3)));
    assert!(speed.ttft_ms.unwrap().p50 >= 400.0, "{speed:?}");
    let rate = speed.tokens_per_sec.unwrap().p50;
    // Told 300 a second: a busy machine reads them later, never much sooner.
    assert!((30.0..600.0).contains(&rate), "{speed:?}");

    assert_eq!(m.rate.len(), 2);
    assert_eq!((m.rate[0].started, m.rate[0].rate_limited), (1, 0), "{:?}", m.rate[0]);
    assert!(m.rate[1].rate_limited > 20, "{:?}", m.rate[1]);
    assert_eq!(m.sustained_rps, Some(1.0));

    let levels: Vec<(u32, f64)> = m.concurrency.iter().map(|r| (r.level, r.failed_share)).collect();
    assert_eq!(levels[..2], [(1, 0.0), (2, 0.0)], "{:?}", m.concurrency);
    assert!(m.concurrency[2].replies.get(&Class::RateLimited).is_some_and(|n| *n > 0), "{:?}", m.concurrency[2]);
    assert!(m.concurrency[1].peak_in_flight <= 2 && m.concurrency[2].peak_in_flight >= 3, "{:?}", m.concurrency);
    assert_eq!(m.max_clean_concurrency, Some(2));

    let retry = m.retry.as_ref().unwrap();
    assert!(retry.rate_limited > 0, "{retry:?}");
    assert_eq!(retry.retry_after_ms, Some(1000.0));
    assert_eq!(retry.honored, Some(Class::Good), "{retry:?}");

    assert_eq!(report.requests, fake.stats().requests);
    assert_eq!(m.requests, usize::try_from(report.requests).unwrap());
    assert!(report.stopped_early.is_none());
    assert!(report.providers[0].limiter.rate_limited > 0, "the concurrency 429s reached the limiter");
}

#[tokio::test]
async fn bad_replies_are_counted_per_model() {
    let script = Script {
        faults: vec![
            Fault::new(FaultKind::Lazy).on([1]),
            Fault::new(FaultKind::Empty).on([2]),
            Fault { after_chunks: Some(3), ..Fault::new(FaultKind::Drop) }.on([3]),
            Fault::new(FaultKind::Length).on([4]),
            Fault::new(FaultKind::ContentFilter).on([5]),
            Fault::http(503).on([6]),
        ],
        rules: vec![Rule::new("record").reply(Reply { text: Some("Recording.".into()), ..record() })],
        ..Script::default()
    };
    let mut settings = settings(&[Phase::Speed]);
    settings.samples = 7;
    let (_, fake) = FakeServer::start(script).await.unwrap();
    let (cfg, env) = config(&fake, 50.0, 10);
    let report = bench(targets(&cfg, &env, &[], &[]).unwrap(), settings, CancellationToken::new()).await;
    let replies = &report.providers[0].models[0].replies;
    let expect: BTreeMap<Class, u64> = [
        (Class::Lazy, 1),
        (Class::Empty, 1),
        (Class::Dropped, 1),
        (Class::Truncated, 1),
        (Class::Filtered, 1),
        (Class::Failed, 1),
        (Class::Good, 1),
    ]
    .into();
    assert_eq!(*replies, expect);
    let samples = &report.providers[0].models[0].error_samples;
    assert!(samples[&Class::Failed].contains("503"), "{samples:?}");
}

#[tokio::test]
async fn the_budget_caps_the_run_and_the_output_never_shows_the_key() {
    let leak = Fault { message: Some(format!("upstream echoed {TEST_KEY}")), ..Fault::http(500) }.on([2]);
    let script = Script { faults: vec![leak], rules: vec![Rule::new("record").reply(record())], ..Script::default() };
    let (_, fake) = FakeServer::start(script).await.unwrap();
    let (cfg, env) = config(&fake, 50.0, 10);
    let mut settings = settings(&[Phase::Speed, Phase::Rate]);
    settings.samples = 10;
    settings.max_requests = 4;
    let report = bench(targets(&cfg, &env, &[], &[]).unwrap(), settings, CancellationToken::new()).await;
    assert_eq!(report.requests, 4);
    assert_eq!(fake.stats().requests, 4);
    assert!(report.stopped_early.as_deref().unwrap().contains("budget"), "{:?}", report.stopped_early);
    let json = serde_json::to_string(&report).unwrap();
    let text = summary(&report, Path::new("bench-report.json"));
    assert!(json.contains("<redacted>"), "the echoed key was kept, masked: {json}");
    assert!(!json.contains(TEST_KEY) && !text.contains(TEST_KEY));
    assert!(text.contains("fake (account fake, 127.0.0.1:"), "{text}");
    assert!(text.contains("Stopped early"), "{text}");
}

#[tokio::test]
async fn cancelling_stops_the_run() {
    let (_, fake) = FakeServer::start(Script::default()).await.unwrap();
    let (cfg, env) = config(&fake, 50.0, 10);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let report = bench(targets(&cfg, &env, &[], &[]).unwrap(), settings(&[Phase::Speed]), cancel).await;
    assert_eq!(report.requests, 0);
    assert_eq!(report.stopped_early.as_deref(), Some("interrupted"));
}

#[test]
fn targets_come_from_the_config() {
    let text = "[providers.a]\nbase_url = \"https://api.example.com:8443/v1\"\napi_key_env = \"A_KEY\"\nmodel = \"big\"\n\
                    fast_model = \"small\"\naccount = \"shared\"\n\
                    [providers.b]\nbase_url = \"https://b.example.com/v1\"\nmodel = \"other\"\naccount = \"shared\"\n";
    let cfg = Config::parse(text).unwrap();
    let env = Env::new(HashMap::from([("A_KEY".to_owned(), "sk-a-secret".to_owned())]));
    let all = targets(&cfg, &env, &[], &[]).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        (all[0].host.as_str(), all[0].models.clone()),
        ("api.example.com:8443", vec!["big".into(), "small".into()])
    );
    assert!(Arc::ptr_eq(&all[0].limiter, &all[1].limiter), "one limiter per account");
    let only = targets(&cfg, &env, &["b".into()], &["m1".into()]).unwrap();
    assert_eq!((only.len(), only[0].models.clone()), (1, vec!["m1".to_owned()]));
    let e = targets(&cfg, &env, &["zz".into()], &[]).err().unwrap().to_string();
    assert!(e.contains("\"zz\"") && e.contains("a, b"), "{e}");
    let e = targets(&cfg, &Env::new(HashMap::new()), &["a".into()], &[]).err().unwrap().to_string();
    assert!(e.contains("A_KEY") && !e.contains("secret"), "{e}");
    assert!(targets(&Config::default(), &env, &[], &[]).is_err());
}

#[test]
fn targets_use_the_providers_reasoning_setting() {
    let text = "[providers.on]\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\nsend_reasoning = true\n\
                [providers.off]\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\n\
                [providers.ds]\nbase_url = \"https://api.deepseek.com/v1\"\nmodel = \"m\"\n";
    let cfg = Config::parse(text).unwrap();
    let targets = targets(&cfg, &Env::default(), &[], &[]).unwrap();
    let shown = |id: &str| {
        format!("{:?}", targets.iter().find(|target| target.provider == id).expect("the target exists").client)
    };
    assert!(shown("on").contains("send_reasoning: true"), "{}", shown("on"));
    assert!(shown("off").contains("send_reasoning: false"), "{}", shown("off"));
    assert!(shown("ds").contains("send_reasoning: true"), "{}", shown("ds"));
}

#[test]
fn durations_and_distributions() {
    assert_eq!(parse_duration("20s"), Ok(Duration::from_secs(20)));
    assert_eq!(parse_duration("1m"), Ok(Duration::from_secs(60)));
    assert_eq!(parse_duration("1500ms"), Ok(Duration::from_millis(1500)));
    assert_eq!(parse_duration("2.5"), Ok(Duration::from_millis(2500)));
    assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
    assert!(parse_duration("-1s").is_err() && parse_duration("5h").is_err() && parse_duration("soon").is_err());
    assert_eq!(dist([3.0, 1.0, 2.0, f64::NAN]), Some(Dist { n: 3, p50: 2.0, p95: 2.0, max: 3.0 }));
    assert_eq!(dist(Vec::new()), None);
    let many = dist((1..=100).map(f64::from)).unwrap();
    assert_eq!((many.p50, many.p95, many.max), (50.0, 95.0, 100.0));
}
