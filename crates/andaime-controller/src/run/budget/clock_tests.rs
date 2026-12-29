//! Days are those of the calendar.

use super::*;
use crate::run::budget::testkit::NOON;

#[test]
fn days_are_utc_civil_dates() {
    assert_eq!(utc_day(0), "1970-01-01");
    assert_eq!(utc_day(-1), "1969-12-31");
    assert_eq!(utc_day(1_700_000_000_000), "2023-11-14");
    assert_eq!(utc_day(951_782_400_000), "2000-02-29");
    assert_eq!(utc_day(1_709_164_800_000), "2024-02-29");
    assert_eq!(utc_day(1_709_251_199_999), "2024-02-29");
    assert_eq!(utc_day(1_709_251_200_000), "2024-03-01");
    assert_eq!(utc_day(NOON), "2026-12-18");
    assert_eq!(utc_day(4_102_444_800_000), "2100-01-01");
}
