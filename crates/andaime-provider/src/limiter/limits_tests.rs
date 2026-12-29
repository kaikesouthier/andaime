//! A setting that makes no sense is named.

use super::*;
use crate::limiter::tests::limits;
use crate::limiter::{Lane, Limiter};

#[test]
fn validation_names_the_field() {
    let err = |l: Limits| l.validate().unwrap_err().to_string();
    assert_eq!(err(limits(0, 1.0)), "max_concurrency: must be at least 1");
    assert_eq!(
        err(Limits { reserve_for_control: 64, ..Limits::default() }),
        "reserve_for_control: must be smaller than max_concurrency"
    );
    assert_eq!(err(limits(1, 0.0)), "max_rps: must be greater than 0");
    assert_eq!(err(limits(1, f64::NAN)), "max_rps: must be greater than 0");
    assert_eq!(
        err(Limits { climb_rps: 1.9, ..Limits::default() }),
        "climb_rps: must be 0 or a finite number of at least max_rps"
    );
    assert_eq!(
        err(Limits { min_rps: 9.0, ..Limits::default() }),
        "min_rps: must be greater than 0 and at most max_rps"
    );
    assert_eq!(
        err(Limits { min_rps: 0.0, ..Limits::default() }),
        "min_rps: must be greater than 0 and at most max_rps"
    );
    for factor in [0.0, 1.0, 1.5, f64::NAN] {
        assert_eq!(
            err(Limits { decrease_factor: factor, ..Limits::default() }),
            "decrease_factor: must be greater than 0 and less than 1"
        );
    }
    assert_eq!(
        err(Limits { increase_step: -1.0, ..Limits::default() }),
        "increase_step: must be a finite number, 0 or more"
    );
    assert_eq!(
        err(Limits { recover_after_secs: f64::INFINITY, ..Limits::default() }),
        "recover_after_secs: must be a finite number, 0 or more"
    );
    assert_eq!(
        err(Limits { max_backoff_secs: 121.0, ..Limits::default() }),
        "max_backoff_secs: must be at least default_pause_secs and at most 120"
    );
    assert_eq!(
        err(Limits { default_pause_secs: 9.0, ..Limits::default() }),
        "max_backoff_secs: must be at least default_pause_secs and at most 120"
    );
    assert!(matches!(Limiter::new("p", limits(0, 1.0)), Err(LimitsError::MaxConcurrency)));
}

#[test]
fn limits_parse_with_defaults_and_refuse_unknown_fields() {
    let l: Limits = serde_json::from_str(r#"{"max_rps": 2.5, "reserve_for_control": 1}"#).unwrap();
    assert_eq!(l, Limits { max_rps: 2.5, reserve_for_control: 1, ..Limits::default() });
    assert!(serde_json::from_str::<Limits>(r#"{"max_rsp": 2.5}"#).is_err());
    assert_eq!(serde_json::to_value(Lane::Control).unwrap(), "control");
    assert_eq!(serde_json::from_str::<Lane>(r#""bulk""#).unwrap(), Lane::Bulk);
}
