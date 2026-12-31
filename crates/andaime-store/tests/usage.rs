//! The daily usage table against absurd usage reports (review M2-A: failed before its fix).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_core::Usage;
use andaime_store::Store;

/// `add_usage` used to saturate one request's count at `i64::MAX` but not the SQL sum: the next
/// request of that day, provider and model overflowed `input + excluded.input`, SQLite turned the
/// column into a REAL, and every later `usage_on` of the day failed on that row. One absurd usage
/// report from a provider (driftwood is a third-party gateway) then made `Budget::load` fail for
/// the rest of the UTC day, so a restarted controller could not read the day back.
#[tokio::test]
async fn one_absurd_usage_report_does_not_break_the_days_usage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let absurd = Usage { input_tokens: u64::MAX, ..Usage::default() };
    let normal = Usage { input_tokens: 1_000, output_tokens: 100, ..Usage::default() };
    store.add_usage("2026-12-18", "driftwood", "qwen", "worker", Some("shop"), None, None, &absurd).await.unwrap();
    let second = store.add_usage("2026-12-18", "driftwood", "qwen", "worker", Some("shop"), None, None, &normal).await;
    let day = store.usage_on("2026-12-18").await;
    assert!(day.is_ok(), "after one absurd report and one normal one (write: {second:?}), the day reads {day:?}");
    let by_role = store.usage_by_role_on("2026-12-18").await;
    assert!(by_role.is_ok(), "the day per role reads {by_role:?}");
}
