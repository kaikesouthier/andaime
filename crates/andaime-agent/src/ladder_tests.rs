use super::*;
use proptest::prelude::*;

const J: Duration = Duration::from_millis(100);

fn ladder() -> Ladder {
    Ladder::new(LadderConfig::default(), true, true)
}

fn retry(step: Step) -> Retry {
    match step {
        Step::Retry(r) => r,
        other => panic!("expected a retry, got {other:?}"),
    }
}

#[test]
fn a_dropped_stream_is_retried_at_once_then_a_little_later() {
    let mut l = ladder();
    let first = retry(l.on_bad(BadKind::Dropped, None, J));
    assert_eq!(first, Retry { wait: J, route: Route::Main, force_tool: false, nudge: None, more_tokens: false });
    let second = retry(l.on_bad(BadKind::Empty, None, J));
    assert_eq!(second.wait, Duration::from_secs(1) + J);
}

#[test]
fn a_lazy_turn_is_retried_with_a_tool_call_required_then_a_reminder() {
    let mut l = ladder();
    let first = retry(l.on_bad(BadKind::Lazy, None, J));
    assert!(first.force_tool);
    assert_eq!(first.nudge, None, "the first retry keeps the request identical but for tool_choice");
    let second = retry(l.on_bad(BadKind::Lazy, None, J));
    assert!(second.force_tool);
    assert_eq!(second.nudge, Some(Nudge::Continue));
}

#[test]
fn a_long_answer_that_broke_off_is_asked_for_shorter() {
    let mut l = ladder();
    for _ in 0..2 {
        let r = retry(l.on_bad(BadKind::LongLost, None, J));
        assert_eq!((r.nudge, r.route, r.more_tokens), (Some(Nudge::Shorter), Route::Main, false));
    }
    assert!(Nudge::Shorter.text().contains("Keep this one short"));
}

#[test]
fn a_cut_off_turn_asks_for_smaller_steps_and_more_room() {
    let r = retry(ladder().on_bad(BadKind::Truncated, None, J));
    assert_eq!(r.nudge, Some(Nudge::SmallerSteps));
    assert!(r.more_tokens);
}

#[test]
fn a_model_limit_moves_to_the_fallback_model_at_once() {
    let mut l = ladder();
    let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(30)), J));
    assert_eq!((r.route, r.wait), (Route::Fallback, J));
    // Later retries stay on the fallback.
    assert_eq!(retry(l.on_bad(BadKind::Dropped, None, J)).route, Route::Fallback);
    // The fallback over its limit too: wait what it asked, capped.
    let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(600)), J));
    assert_eq!(r.wait, Duration::from_secs(120) + J);
}

#[test]
fn a_short_model_limit_is_waited_out_once_before_the_fallback() {
    let mut l = ladder();
    let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(5)), J));
    assert_eq!((r.route, r.wait), (Route::Main, Duration::from_secs(5) + J), "the main model is back soon");
    let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(5)), J));
    assert_eq!((r.route, r.wait), (Route::Fallback, J), "limited again: the fallback");
    // Just over ten seconds, or no wait named: the fallback at once.
    for asked in [Some(Duration::from_secs(11)), None] {
        let r = retry(ladder().on_bad(BadKind::ModelLimited, asked, J));
        assert_eq!((r.route, r.wait), (Route::Fallback, J), "{asked:?}");
    }
}

#[test]
fn without_a_fallback_a_model_limit_waits_what_it_asked() {
    let mut l = Ladder::new(LadderConfig::default(), false, true);
    let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(25)), J));
    assert_eq!((r.route, r.wait), (Route::Main, Duration::from_secs(25) + J));
}

#[test]
fn an_unavailable_model_moves_to_the_fallback_then_the_rescue_then_parks() {
    let mut l = ladder();
    let r = retry(l.on_bad(BadKind::Unavailable, None, J));
    assert_eq!((r.route, r.wait, r.force_tool, r.nudge), (Route::Fallback, Duration::ZERO, false, None));
    let r = retry(l.on_bad(BadKind::Unavailable, None, J));
    assert_eq!(r.route, Route::Rescue, "the fallback unavailable too: try the rescue route");
    assert_eq!(l.on_bad(BadKind::Unavailable, None, J), Step::Park, "a rescue that is unavailable parks");
    // Without a fallback, an independent rescue route is still tried; without one, park.
    let mut l = Ladder::new(LadderConfig::default(), false, true);
    assert_eq!(retry(l.on_bad(BadKind::Unavailable, None, J)).route, Route::Rescue);
    let mut l = Ladder::new(LadderConfig::default(), false, false);
    assert_eq!(l.on_bad(BadKind::Unavailable, None, J), Step::Park);
    assert_eq!(l.attempts(), 1);
    assert!(!BadKind::Unavailable.is_provider_fault(), "a spent budget is not an outage");
}

#[test]
fn a_failed_turn_honors_the_wait_its_error_named_up_to_the_cap() {
    let mut l = ladder();
    let r = retry(l.on_bad(BadKind::Failed, Some(Duration::from_secs(3)), J));
    assert_eq!((r.route, r.wait), (Route::Main, Duration::from_secs(3) + J));
    let r = retry(l.on_bad(BadKind::Failed, Some(Duration::from_secs(3600)), J));
    assert_eq!(r.wait, Duration::from_secs(120) + J, "never beyond max_model_wait_secs");
}

#[test]
fn three_filter_stops_in_a_row_go_to_the_rescue_model() {
    let mut l = ladder();
    retry(l.on_bad(BadKind::Filtered, None, J));
    retry(l.on_bad(BadKind::Filtered, None, J));
    let r = retry(l.on_bad(BadKind::Filtered, None, J));
    assert_eq!(r.route, Route::Rescue);
    assert!(r.force_tool);
    assert_eq!(l.on_bad(BadKind::Filtered, None, J), Step::Park, "a failed rescue parks");
}

#[test]
fn a_filter_streak_is_broken_by_another_failure() {
    let mut l = ladder();
    retry(l.on_bad(BadKind::Filtered, None, J));
    retry(l.on_bad(BadKind::Filtered, None, J));
    retry(l.on_bad(BadKind::Dropped, None, J));
    assert_eq!(retry(l.on_bad(BadKind::Filtered, None, J)).route, Route::Main);
}

#[test]
fn an_overflow_compacts_once_then_rescues_then_parks() {
    let mut l = ladder();
    assert_eq!(l.on_bad(BadKind::Overflow, None, J), Step::Compact);
    assert_eq!(retry(l.on_bad(BadKind::Overflow, None, J)).route, Route::Rescue);
    assert_eq!(l.on_bad(BadKind::Overflow, None, J), Step::Park);
}

#[test]
fn out_of_retries_it_climbs_compact_rescue_park() {
    let mut l = ladder();
    for _ in 0..5 {
        assert_eq!(retry(l.on_bad(BadKind::Dropped, None, J)).route, Route::Main);
    }
    assert_eq!(l.on_bad(BadKind::Dropped, None, J), Step::Compact);
    assert_eq!(retry(l.on_bad(BadKind::Dropped, None, J)).route, Route::Rescue);
    assert_eq!(l.on_bad(BadKind::Dropped, None, J), Step::Park);
    assert_eq!(l.on_bad(BadKind::Dropped, None, J), Step::Park, "parked stays parked");
}

#[test]
fn without_a_rescue_model_it_parks_after_compacting() {
    let mut l = Ladder::new(LadderConfig { max_retries: 1, ..LadderConfig::default() }, false, false);
    retry(l.on_bad(BadKind::Empty, None, J));
    assert_eq!(l.on_bad(BadKind::Empty, None, J), Step::Compact);
    assert_eq!(l.on_bad(BadKind::Empty, None, J), Step::Park);
}

#[test]
fn only_provider_faults_count_for_the_breaker() {
    assert!(BadKind::Failed.is_provider_fault());
    assert!(BadKind::Dropped.is_provider_fault());
    assert!(BadKind::Empty.is_provider_fault());
    assert!(!BadKind::Refused.is_provider_fault());
    assert!(!BadKind::Filtered.is_provider_fault(), "a content filter stop is not an outage");
    assert!(!BadKind::ModelLimited.is_provider_fault());
    assert!(!BadKind::Unavailable.is_provider_fault());
    assert!(!BadKind::Lazy.is_provider_fault());
    assert!(!BadKind::Truncated.is_provider_fault());
    assert!(!BadKind::LongLost.is_provider_fault());
}

fn kind() -> impl Strategy<Value = BadKind> {
    prop_oneof![
        Just(BadKind::Failed),
        Just(BadKind::Refused),
        Just(BadKind::Overflow),
        Just(BadKind::Dropped),
        Just(BadKind::Empty),
        Just(BadKind::Lazy),
        Just(BadKind::Filtered),
        Just(BadKind::Truncated),
        Just(BadKind::Runaway),
        Just(BadKind::LongLost),
        Just(BadKind::ModelLimited),
        Just(BadKind::Unavailable),
    ]
}

proptest! {
    /// Whatever goes wrong, a turn parks within the bound; it compacts and rescues at most
    /// once each; no wait is longer than the caps allow.
    #[test]
    fn every_turn_ends(
        kinds in prop::collection::vec(kind(), 1..40),
        max_retries in 0u32..8,
        fallback: bool,
        rescue: bool,
        jitter_ms in 0u64..=250,
    ) {
        let cfg = LadderConfig { max_retries, ..LadderConfig::default() };
        let mut l = Ladder::new(cfg, fallback, rescue);
        let jitter = Duration::from_millis(jitter_ms);
        let (mut compacts, mut rescues, mut parked_at) = (0, 0, None);
        for (i, k) in kinds.iter().cycle().take(64).enumerate() {
            match l.on_bad(*k, Some(Duration::from_secs(1000)), jitter) {
                Step::Compact => compacts += 1,
                Step::Park => { parked_at.get_or_insert(i); }
                Step::Retry(r) => {
                    prop_assert!(parked_at.is_none(), "a retry after parking");
                    if r.route == Route::Rescue { rescues += 1; }
                    if r.route == Route::Fallback { prop_assert!(fallback); }
                    let cap = Duration::from_secs(u64::from(cfg.max_model_wait_secs.max(cfg.max_wait_secs)));
                    prop_assert!(r.wait <= cap + jitter);
                }
            }
        }
        prop_assert!(compacts <= 1);
        prop_assert!(rescues <= 1);
        prop_assert!(rescue || rescues == 0);
        let parked = parked_at.expect("64 bad attempts must park");
        prop_assert!(u32::try_from(parked).unwrap() < Ladder::bound(cfg));
    }
}
